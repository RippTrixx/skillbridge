//! OPENROUTER BACKEND (per run, OFF by default).
//!
//! A run's config may set `backend = "openrouter"` (REPLAY options or a MINE
//! start). With no such key nothing here is active and every model call goes
//! to Claude Code exactly as before. While a run has it on, the miner's
//! Strong-tier calls go to `https://openrouter.ai/api/v1/chat/completions`
//! instead of `claude -p`:
//!
//! - one-shot replies (coop steps, dry one-shots, Strong tasks) are one chat
//!   completion with the same system prompt and the same user prompt;
//! - an agent-tools session (derive, fix, skill write, intents) is a real
//!   tool-calling loop in this file against the SAME `/mcp-box/<token>` MCP
//!   server Claude Code talks to (same two tools, same box, same step budget,
//!   same advisory verify_check). Only SkillBridge's own verify run after the
//!   batch sets a status; nothing here writes a skill or a status.
//!   A reply with no tool call whose text holds tool-call markup (a model
//!   writing its call as text, e.g. DeepSeek DSML) is not a final answer: it
//!   gets one corrective nudge, and a repeat fails the session loud. The
//!   markup is never parsed into a call.
//!
//! Money: every reply's `usage` (tokens and `cost`, which OpenRouter returns on
//! every response) goes into a ledger, per vein and per run, written to
//! `<workspaces>/.dos/v2/openrouter/<run>.json`. An optional per-run cap
//! (`openrouter_cap_usd`, unset by default) refuses any call whose worst case
//! (prompt at the highest input rate + max_tokens at the output rate) would
//! pass it, and stops the run cleanly. HTTP 402 (credits), a 403 key/budget
//! limit and a persistent 429 come back as a usage wall: the run pauses the way
//! it does on Claude's usage limit, and the reason is recorded in the ledger.
//!
//! The key: `OPENROUTER_API_KEY` in the server key file (keys.env, the file
//! the Settings page edits), the environment, or /etc/skillbridge/env.
//! It is only ever sent as the Authorization header and is never logged,
//! written or shown. `OPENROUTER_BASE_URL` may point the client elsewhere
//! (https, or http on loopback only).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::claude_code::{SessionEnd, StreamEvent, Usage};

/// The default model, picked by the player (2026-12-17): DeepSeek V4.1
/// Flash, a reasoning model with tool calls and a 1M context. A run config's
/// `openrouter_model` overrides it.
pub const DEFAULT_MODEL: &str = "deepseek/deepseek-v4.1-flash-1214";
pub const DEFAULT_BASE: &str = "https://openrouter.ai/api/v1";
/// Most output tokens per reply (a dry one-shot writes several skills).
pub const DEFAULT_MAX_TOKENS: u32 = 16_000;
/// 429: tries after the first, each waiting Retry-After (at most this long).
const RATE_RETRIES: u32 = 3;
const RATE_WAIT_MAX_SECS: u64 = 60;
/// 408/502/503/504: tries after the first.
const BLIP_RETRIES: u32 = 2;
/// Longest one HTTP request may take.
const REQUEST_SECS_MAX: u64 = 600;
/// Prompt tokens assumed per character for the cap's worst case (real text
/// runs ~0.25-0.33; 0.5 keeps the estimate above the bill).
const TOKENS_PER_CHAR_WORST: f64 = 0.5;
/// The MCP tool names Claude Code would see (for the event stream and logs).
const TOOL_PREFIX: &str = "mcp__skillbridge__";
/// Corrective nudges one tools session gets in all for a reply that wrote
/// its tool call as text markup (each nudge only after such a reply; a
/// repeat right after a nudge fails the session at once).
pub const MARKUP_NUDGES_MAX: u32 = 3;
/// An empty reply (no text, no tool calls) is sent again this many times
/// with the very same request; one more in a row fails loud
/// (`model_empty_reply`), never a silent finish.
pub const EMPTY_REPLY_RETRIES: u32 = 1;

/// Tool-call markup written as plain text instead of a real tool call: the
/// chat-template tokens open models use for tool calls (DeepSeek DSML and
/// `<｜tool▁calls…｜>`, `<tool_call>`, `<function_calls>` / `<invoke name=…>`,
/// `<function=…>`, `[TOOL_CALLS]`, `<|python_tag|>`). Returns the marker
/// found. Generic: it names no model and no tool, and the text is never
/// parsed into a call. Fullwidth bars and `▁` are folded and whitespace is
/// dropped first, so a spaced tag (`<｜DSML｜ calls>`) still counts.
pub fn text_tool_markup(content: &str) -> Option<&'static str> {
    const MARKERS: &[&str] = &["|dsml|", "<|tool_call", "<tool_call", "<function_call", "<function=", "<invokename=", "[tool_calls]", "<|python_tag|>"];
    let norm: String = content
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '｜' => '|',
            '▁' => '_',
            c => c,
        })
        .collect::<String>()
        .to_lowercase();
    MARKERS.iter().find(|m| norm.contains(**m)).copied()
}

/// The one corrective message sent after a text-markup reply.
pub fn markup_nudge(marker: &str) -> String {
    format!("Your last reply contained tool-call markup as plain text (`{marker}`), so no tool ran. Use a real tool call via the tools API (box_exec or verify_check); never write a tool call as text. If you are finished, reply with the final JSON only.")
}

fn d_max_tokens() -> u32 {
    DEFAULT_MAX_TOKENS
}

/// One run's OpenRouter settings. None anywhere means the Claude backend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrCfg {
    pub model: String,
    /// Optional hard cap in USD for the whole run. Unset (the default): no
    /// per-run cap; the key's own limit at OpenRouter is the ceiling (402/403).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_usd: Option<f64>,
    #[serde(default = "d_max_tokens")]
    pub max_tokens: u32,
    /// The run named its model (`openrouter_model`). When it didn't, the
    /// cartridge's run config `openrouter_model` (if any) is used, else
    /// DEFAULT_MODEL.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_given: bool,
}

impl OrCfg {
    /// Reads the run-config keys. `backend` absent or "claude": None (and any
    /// `openrouter_*` key is refused, so a typo can't silently run on Claude).
    pub fn from_args(backend: Option<&str>, model: Option<String>, cap_usd: Option<f64>, max_tokens: Option<u32>) -> std::result::Result<Option<OrCfg>, String> {
        let b = backend.map(|b| b.trim().to_ascii_lowercase()).unwrap_or_else(|| "claude".into());
        match b.as_str() {
            "claude" => {
                if model.is_some() || cap_usd.is_some() || max_tokens.is_some() {
                    return Err("openrouter_model / openrouter_cap_usd / openrouter_max_tokens need backend \"openrouter\"".into());
                }
                Ok(None)
            }
            "openrouter" => {
                let named = model.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
                let model_given = named.is_some();
                let model = named.unwrap_or_else(|| DEFAULT_MODEL.into());
                if !model_id_ok(&model) {
                    return Err(format!("`{model}` is not an OpenRouter model id (like {DEFAULT_MODEL})"));
                }
                if let Some(c) = cap_usd {
                    if !c.is_finite() || c <= 0.0 || c > 10_000.0 {
                        return Err("openrouter_cap_usd must be a dollar amount above 0 (or left out for no per-run cap)".into());
                    }
                }
                let max_tokens = max_tokens.unwrap_or(DEFAULT_MAX_TOKENS).clamp(64, 64_000);
                Ok(Some(OrCfg { model, cap_usd, max_tokens, model_given }))
            }
            other => Err(format!("backend must be \"claude\" or \"openrouter\", not \"{other}\"")),
        }
    }
}

/// `vendor/model[:variant]`, plain characters only.
pub fn model_id_ok(m: &str) -> bool {
    m.len() <= 120 && m.contains('/') && m.chars().all(|c| c.is_ascii_alphanumeric() || "/._:~-".contains(c)) && !m.starts_with('/') && !m.ends_with('/')
}

// ------------------------------------------------------------------ prices

/// USD per token. The cap's worst case uses the highest tier of each.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Prices {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    /// The highest input-side rate of any tier (input or cache write).
    pub worst_input: f64,
    /// The highest output rate of any tier.
    pub worst_output: f64,
}

impl Prices {
    pub fn cost(&self, u: &Usage) -> f64 {
        u.input as f64 * self.input + u.cache_read as f64 * self.cache_read + u.cache_create as f64 * self.cache_write + u.output as f64 * self.output
    }
}

fn num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::String(s) => s.trim().parse().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
    .filter(|x: &f64| x.is_finite() && *x >= 0.0)
}

/// The model's prices from `GET /api/v1/models`.
pub fn parse_prices(models: &Value, model: &str) -> Option<Prices> {
    let m = models.get("data")?.as_array()?.iter().find(|m| m.get("id").and_then(Value::as_str) == Some(model))?;
    let p = m.get("pricing")?;
    let input = num(p.get("prompt"))?;
    let output = num(p.get("completion"))?;
    let cache_read = num(p.get("input_cache_read")).unwrap_or(input);
    let cache_write = num(p.get("input_cache_write")).unwrap_or(input);
    let mut worst_input = input.max(cache_write).max(num(p.get("input_cache_write_1h")).unwrap_or(0.0));
    let mut worst_output = output.max(num(p.get("internal_reasoning")).unwrap_or(0.0));
    for o in p.get("overrides").and_then(Value::as_array).into_iter().flatten() {
        for k in ["prompt", "input_cache_write", "input_cache_write_1h"] {
            worst_input = worst_input.max(num(o.get(k)).unwrap_or(0.0));
        }
        worst_output = worst_output.max(num(o.get("completion")).unwrap_or(0.0));
    }
    Some(Prices { input, output, cache_read, cache_write, worst_input, worst_output })
}

// ------------------------------------------------------------------ ledger

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Tally {
    pub calls: u64,
    /// All prompt tokens (fresh + cache reads + cache writes).
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
}

impl Tally {
    fn add(&mut self, u: &Usage, cost: f64) {
        self.calls += 1;
        self.prompt_tokens += u.all_input();
        self.cached_tokens += u.cache_read;
        self.cache_write_tokens += u.cache_create;
        self.completion_tokens += u.output;
        self.cost_usd += cost;
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Pause {
    pub at: u64,
    pub status: u16,
    pub reason: String,
    pub until: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Ledger {
    pub run: String,
    pub model: String,
    pub cap_usd: Option<f64>,
    pub started: u64,
    pub total: Tally,
    pub per_vein: BTreeMap<String, Tally>,
    /// Usage walls (402 / key limit / persistent 429) with their reason.
    pub pauses: Vec<Pause>,
    /// Why the run was stopped by this backend (the cap), if it was.
    pub stopped: Option<String>,
    /// Calls whose cost OpenRouter didn't return (priced from the model's rates).
    pub cost_estimated_calls: u64,
    /// Empty replies (no text, no tool calls; not a max_tokens cut): each one
    /// seen, the ones sent again with the same request, and the ones that
    /// failed loud as `model_empty_reply` (a second in a row).
    pub empty_replies: u64,
    pub empty_retries: u64,
    pub empty_failures: u64,
    /// One row per empty reply, in order.
    pub empty_events: Vec<EmptyEvent>,
    #[serde(skip)]
    pub vein: String,
}

/// One empty reply and what the loop did with it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EmptyEvent {
    pub at: u64,
    /// The vein or batch label the call counted for.
    pub vein: String,
    /// "step" (the one-step JSON loop / one-shots, `ask`) or "tools" (the tool loop).
    pub path: String,
    pub finish: String,
    pub output_tokens: u64,
    /// "retry" (sent again, same request) or "fail" (model_empty_reply).
    pub action: String,
}

/// A reply with nothing in it: no text and no tool calls. A reply cut at
/// max_tokens (`finish_reason: length`) is not one: the same request would
/// only be cut again, so it keeps its own error.
pub fn is_empty_reply(c: &Completion) -> bool {
    c.content.trim().is_empty() && c.tool_calls.is_empty() && c.finish != "length"
}

/// The loud failure for a second empty reply in a row. Classifies as Other
/// (not a usage wall, not transient): the batch fails, it is not parked.
pub fn empty_reply_error(model: &str, finish: &str) -> String {
    format!(
        "OpenRouter model_empty_reply: {model} sent an empty reply (no text, no tool calls; finish_reason {}) again after {EMPTY_REPLY_RETRIES} retry with the same request; nothing to run, so this fails here instead of ending as finished",
        if finish.is_empty() { "?" } else { finish }
    )
}

// ------------------------------------------------------------------ errors

#[derive(Debug, Clone, PartialEq)]
pub enum CallErr {
    /// A usage wall: 402, a key/budget limit, or a 429 that outlived its
    /// retries. The text carries "usage limit reached" (and `|<reset>` when
    /// known) so taskroute::classify reads it as a wall.
    Wall(String),
    /// The per-run cap: nothing was sent.
    Cap(String),
    /// Overloaded / timed out after the retries (classify: Transient).
    Transient(String),
    Other(String),
}

impl CallErr {
    pub fn text(&self) -> String {
        match self {
            CallErr::Wall(s) | CallErr::Cap(s) | CallErr::Transient(s) | CallErr::Other(s) => s.clone(),
        }
    }
}

fn err_message(body: &Value) -> String {
    let e = body.get("error").unwrap_or(body);
    let m = e.get("message").and_then(Value::as_str).unwrap_or("").to_string();
    m.chars().filter(|c| !c.is_control()).take(240).collect()
}

/// ISO-8601 UTC (`2026-10-12T00:00:00.000Z`) to unix seconds.
pub fn iso_epoch(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let p = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (p(0, 4)?, p(5, 7)?, p(8, 10)?, p(11, 13)?, p(14, 16)?, p(17, 19)?);
    // days from civil (Howard Hinnant)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let t = days * 86_400 + h * 3600 + mi * 60 + se;
    u64::try_from(t).ok()
}

/// What an HTTP status + body mean. `retry_after`: seconds from the header.
pub fn classify_http(status: u16, body: &Value, retry_after: Option<u64>, now: u64) -> CallErr {
    let msg = err_message(body);
    let meta = body.pointer("/error/metadata").cloned().unwrap_or(Value::Null);
    let src = meta.get("limit_source").and_then(Value::as_str).unwrap_or("");
    let reset = meta.get("resets_at").and_then(Value::as_str).and_then(iso_epoch).or_else(|| retry_after.map(|s| now + s));
    let bar = reset.map(|r| format!("|{r}")).unwrap_or_default();
    match status {
        402 => CallErr::Wall(format!("OpenRouter usage limit reached (HTTP 402, credit balance: {msg}){bar}")),
        403 if src.contains("budget") || src.contains("limit") || msg.to_lowercase().contains("limit exceeded") => CallErr::Wall(format!("OpenRouter usage limit reached (HTTP 403 key limit: {msg}){bar}")),
        429 => CallErr::Wall(format!("OpenRouter usage limit reached (HTTP 429 rate limit after {RATE_RETRIES} retries: {msg}){bar}")),
        408 | 502 | 503 | 504 => CallErr::Transient(format!("OpenRouter HTTP {status} overloaded or timed out: {msg}")),
        401 => CallErr::Other(format!("OpenRouter HTTP 401: the API key was refused ({msg})")),
        _ => CallErr::Other(format!("OpenRouter HTTP {status}: {msg}")),
    }
}

// ------------------------------------------------------------------ one completion

/// One assistant reply.
#[derive(Debug, Clone, Default)]
pub struct Completion {
    pub content: String,
    /// The assistant message exactly as returned (sent back next turn).
    pub message: Value,
    pub tool_calls: Vec<Value>,
    pub finish: String,
    pub model: String,
    pub usage: Usage,
    pub cost: f64,
    /// Output tokens a reasoning model spent thinking (billed as output).
    pub reasoning_tokens: u64,
}

/// OpenRouter usage -> SkillBridge usage (fresh input excludes cache reads
/// and cache writes) and the reported cost.
pub fn parse_usage(u: &Value) -> (Usage, Option<f64>) {
    let n = |p: &str| u.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    let prompt = n("/prompt_tokens");
    let read = n("/prompt_tokens_details/cached_tokens");
    let write = n("/prompt_tokens_details/cache_write_tokens");
    let usage = Usage { input: prompt.saturating_sub(read + write), cache_read: read, cache_create: write, output: n("/completion_tokens") };
    (usage, u.get("cost").and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0))
}

pub fn parse_completion(v: &Value) -> std::result::Result<(Completion, Option<f64>), CallErr> {
    if v.get("error").is_some_and(|e| !e.is_null()) || v.pointer("/choices/0/error").is_some_and(|e| !e.is_null()) {
        let e = v.get("error").filter(|e| !e.is_null()).or_else(|| v.pointer("/choices/0/error")).cloned().unwrap_or(Value::Null);
        let code = e.get("code").and_then(Value::as_u64).unwrap_or(500) as u16;
        return Err(classify_http(code, &json!({ "error": e }), None, super::taskroute::now_s()));
    }
    let msg = v.pointer("/choices/0/message").cloned().ok_or_else(|| CallErr::Other(format!("OpenRouter: no choices in the reply ({})", v.to_string().chars().take(200).collect::<String>())))?;
    let content = match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(""),
        _ => String::new(),
    };
    let tool_calls = normalize_tool_calls(msg.get("tool_calls"));
    let (usage, cost) = v.get("usage").map(parse_usage).unwrap_or_default();
    let message = echo_message(&msg, &content, &tool_calls);
    let c = Completion {
        content,
        message,
        tool_calls,
        finish: v.pointer("/choices/0/finish_reason").and_then(Value::as_str).unwrap_or("").to_string(),
        model: v.get("model").and_then(Value::as_str).unwrap_or("").to_string(),
        usage,
        cost: 0.0,
        reasoning_tokens: v.pointer("/usage/completion_tokens_details/reasoning_tokens").and_then(Value::as_u64).unwrap_or(0),
    };
    Ok((c, cost))
}

/// Tool calls as the loop runs them, whatever the provider's dialect:
/// every call gets an id (DeepSeek and some open models may omit or repeat
/// one; the tool result must name it), `type: function`, and its arguments
/// as a JSON string (an object is serialized; a ```json fence is stripped).
pub fn normalize_tool_calls(v: Option<&Value>) -> Vec<Value> {
    let Some(arr) = v.and_then(Value::as_array) else { return vec![] };
    let mut seen: Vec<String> = vec![];
    arr.iter()
        .enumerate()
        .filter(|(_, c)| c.pointer("/function/name").and_then(Value::as_str).is_some_and(|n| !n.trim().is_empty()))
        .map(|(i, c)| {
            let mut id = c.get("id").and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
            if id.is_empty() || seen.contains(&id) {
                id = format!("sb_call_{i}");
            }
            seen.push(id.clone());
            let args = match c.pointer("/function/arguments") {
                Some(Value::String(s)) => unfence(s),
                Some(o @ Value::Object(_)) => o.to_string(),
                Some(Value::Null) | None => "{}".into(),
                Some(x) => x.to_string(),
            };
            let name = c.pointer("/function/name").and_then(Value::as_str).unwrap_or("").trim().to_string();
            json!({ "id": id, "type": "function", "function": { "name": name, "arguments": args } })
        })
        .collect()
}

/// `{...}` out of a fenced block (```json ... ```), else the text as given.
fn unfence(s: &str) -> String {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric());
        return rest.trim_end().trim_end_matches("```").trim().to_string();
    }
    t.to_string()
}

/// The assistant message sent back next turn: the text, the normalized tool
/// calls, and the model's reasoning exactly as returned (`reasoning`,
/// `reasoning_details`). Reasoning models (DeepSeek) need their reasoning
/// passed back across the tool calls of one turn; provider-only fields
/// (refusal, annotations, ...) are dropped so no upstream rejects them.
pub fn echo_message(msg: &Value, content: &str, tool_calls: &[Value]) -> Value {
    let mut m = json!({ "role": "assistant", "content": content });
    if !tool_calls.is_empty() {
        m["tool_calls"] = Value::Array(tool_calls.to_vec());
    }
    for k in ["reasoning", "reasoning_details"] {
        if let Some(v) = msg.get(k).filter(|v| !v.is_null()) {
            m[k] = v.clone();
        }
    }
    m
}

// ------------------------------------------------------------------ the run

pub struct OrRun {
    pub cfg: OrCfg,
    base: String,
    key: String,
    prices: Option<Prices>,
    http: reqwest::Client,
    ledger: Mutex<Ledger>,
    report: Option<PathBuf>,
    /// Requests sent to the chat endpoint (the cap test reads it).
    sent: AtomicU64,
    /// Stop the Skill Miner when the cap is reached (off in the smoke).
    stop_miner_on_cap: bool,
}

impl std::fmt::Debug for OrRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrRun").field("cfg", &self.cfg).field("base", &self.base).field("key", &"<hidden>").finish()
    }
}

/// The key: `OPENROUTER_API_KEY` from the environment (`secrets::host_key`).
/// Never printed.
pub fn read_key() -> std::result::Result<String, String> {
    crate::secrets::host_key(KEY_VAR).ok_or_else(|| {
        format!("the OpenRouter backend needs {KEY_VAR}: export it in the environment that runs skillbridge")
    })
}

/// A dollar amount as given, unrounded (`$0.000424`, `$5`): the cap in
/// messages reads exactly as the run config set it.
pub fn usd(x: f64) -> String {
    format!("${x}")
}

/// The key's name in keys.env or /etc/skillbridge/env.
pub const KEY_VAR: &str = "OPENROUTER_API_KEY";

/// The API base: https anywhere, or http on loopback only (the key must
/// never cross a network in the clear).
pub fn base_url() -> std::result::Result<String, String> {
    let b = std::env::var("OPENROUTER_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE.into());
    let b = b.trim().trim_end_matches('/').to_string();
    let ok = b.starts_with("https://") || b.starts_with("http://127.0.0.1:") || b.starts_with("http://localhost:") || b.starts_with("http://[::1]:");
    if ok {
        Ok(b)
    } else {
        Err("OPENROUTER_BASE_URL must be https, or http on 127.0.0.1".into())
    }
}

fn now_s() -> u64 {
    super::taskroute::now_s()
}

impl OrRun {
    /// A run with its prices fetched. With a cap, unknown prices refuse the
    /// run (the cap could not be enforced); without one they are optional.
    pub async fn new(cfg: OrCfg, run: &str, report: Option<PathBuf>, stop_miner_on_cap: bool) -> std::result::Result<OrRun, String> {
        let key = read_key()?;
        let base = base_url()?;
        let http = reqwest::Client::builder().user_agent(concat!("skillbridge/", env!("CARGO_PKG_VERSION"))).build().map_err(|e| format!("http client: {e}"))?;
        let prices = match tokio::time::timeout(Duration::from_secs(20), http.get(format!("{base}/models")).send()).await {
            Ok(Ok(r)) if r.status().is_success() => r.json::<Value>().await.ok().and_then(|v| parse_prices(&v, &cfg.model)),
            _ => None,
        };
        if cfg.cap_usd.is_some() && prices.is_none() {
            return Err(format!("OpenRouter: no prices for `{}` (GET /models), so the spend cap can't be enforced; the run doesn't start", cfg.model));
        }
        let ledger = Ledger { run: run.into(), model: cfg.model.clone(), cap_usd: cfg.cap_usd, started: now_s(), ..Default::default() };
        Ok(OrRun { cfg, base, key, prices, http, ledger: Mutex::new(ledger), report, sent: AtomicU64::new(0), stop_miner_on_cap })
    }

    pub fn prices(&self) -> Option<Prices> {
        self.prices
    }

    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::SeqCst)
    }

    pub fn ledger(&self) -> Ledger {
        self.ledger.lock().map(|l| l.clone()).unwrap_or_default()
    }

    /// Calls from here on count for this vein (or batch) label.
    pub fn set_vein(&self, label: &str) {
        if let Ok(mut l) = self.ledger.lock() {
            l.vein = label.chars().take(200).collect();
        }
    }

    /// One log line for a vein's spend so far.
    pub fn vein_line(&self, label: &str) -> Option<String> {
        let l = self.ledger.lock().ok()?;
        let t = l.per_vein.get(label)?;
        Some(format!("OpenRouter {}: {} call(s), {} in ({} cached, {} cache-write), {} out, ${:.4} (run ${:.4}{})", label.chars().take(120).collect::<String>(), t.calls, t.prompt_tokens, t.cached_tokens, t.cache_write_tokens, t.completion_tokens, t.cost_usd, l.total.cost_usd, l.cap_usd.map(|c| format!(" of {} cap", usd(c))).unwrap_or_default()))
    }

    fn save(&self) {
        let Some(p) = &self.report else { return };
        let Ok(l) = self.ledger.lock() else { return };
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_vec_pretty(&*l).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, p);
        }
    }

    fn record(&self, u: &Usage, reported: Option<f64>) -> f64 {
        let cost = reported.unwrap_or_else(|| self.prices.map(|p| p.cost(u)).unwrap_or(0.0));
        if let Ok(mut l) = self.ledger.lock() {
            l.total.add(u, cost);
            let v = if l.vein.is_empty() { "(no vein)".to_string() } else { l.vein.clone() };
            l.per_vein.entry(v).or_default().add(u, cost);
            if reported.is_none() {
                l.cost_estimated_calls += 1;
            }
        }
        self.save();
        cost
    }

    fn record_pause(&self, status: u16, e: &CallErr) {
        let reason = e.text();
        if let Ok(mut l) = self.ledger.lock() {
            l.pauses.push(Pause { at: now_s(), status, until: super::taskroute::reset_epoch(&reason), reason });
        }
        self.save();
    }

    /// Count one empty reply in the ledger (and the server log).
    fn note_empty(&self, path: &str, c: &Completion, action: &str) {
        if let Ok(mut l) = self.ledger.lock() {
            l.empty_replies += 1;
            match action {
                "retry" => l.empty_retries += 1,
                _ => l.empty_failures += 1,
            }
            let vein = if l.vein.is_empty() { "(no vein)".to_string() } else { l.vein.clone() };
            l.empty_events.push(EmptyEvent { at: now_s(), vein, path: path.into(), finish: c.finish.clone(), output_tokens: c.usage.output, action: action.into() });
        }
        self.save();
        let model = if c.model.is_empty() { self.cfg.model.as_str() } else { c.model.as_str() };
        eprintln!(
            "openrouter: empty reply from {model} ({path} path, finish_reason {}, {} output tokens): {}",
            if c.finish.is_empty() { "?" } else { &c.finish },
            c.usage.output,
            if action == "retry" { "retrying once with the same request" } else { "second in a row, failing loud (model_empty_reply)" }
        );
    }

    /// The most a request with this body can cost (cap check).
    pub fn worst_case(&self, body: &Value, max_tokens: u32) -> f64 {
        let Some(p) = self.prices else { return 0.0 };
        let chars = body.to_string().chars().count() as f64;
        chars * TOKENS_PER_CHAR_WORST * p.worst_input + max_tokens as f64 * p.worst_output
    }

    fn cap_check(&self, body: &Value, max_tokens: u32) -> std::result::Result<(), CallErr> {
        let Some(cap) = self.cfg.cap_usd else { return Ok(()) };
        let spent = self.ledger.lock().map(|l| l.total.cost_usd).unwrap_or(f64::MAX);
        let worst = self.worst_case(body, max_tokens);
        if spent + worst <= cap {
            return Ok(());
        }
        let why = format!("OpenRouter spend cap reached: ${spent:.4} spent of the {} cap, and the next call could cost up to ${worst:.4}; the run stops here (nothing more is sent)", usd(cap));
        if let Ok(mut l) = self.ledger.lock() {
            l.stopped.get_or_insert_with(|| why.clone());
        }
        self.save();
        if self.stop_miner_on_cap {
            super::miner::MINER.stop();
        }
        Err(CallErr::Cap(why))
    }

    /// The request body (model, messages, tools, cache hint for Anthropic).
    pub fn body(&self, messages: &[Value], tools: Option<&Value>, max_tokens: u32, session: Option<&str>) -> Value {
        let mut b = json!({ "model": self.cfg.model, "messages": messages, "max_tokens": max_tokens });
        if let Some(t) = tools {
            b["tools"] = t.clone();
            b["tool_choice"] = json!("auto");
        }
        if let Some(s) = session {
            b["session_id"] = json!(s.chars().take(200).collect::<String>());
        }
        // Anthropic needs an explicit cache hint; top-level automatic caching
        // moves the breakpoint forward as the conversation grows.
        if self.anthropic() {
            b["cache_control"] = json!({ "type": "ephemeral" });
        }
        b
    }

    fn anthropic(&self) -> bool {
        self.cfg.model.starts_with("anthropic/") || self.cfg.model.starts_with("~anthropic/")
    }

    /// A one-shot request (system + one user prompt). Each step of the
    /// one-step loop is a NEW two-message request whose user prompt differs
    /// from the last one, so the top-level hint (a breakpoint at the end of
    /// the user prompt) wrote the whole prompt to the cache every call
    /// (1.25x input) and no later call could read it. Anthropic models get
    /// the breakpoint on the system prompt instead: the part that repeats
    /// from step to step is written once and read after; the user prompt is
    /// plain input. The text sent is the same.
    pub fn ask_body(&self, system: &str, prompt: &str, max_tokens: u32) -> Value {
        if !self.anthropic() {
            return self.body(&[json!({ "role": "system", "content": system }), json!({ "role": "user", "content": prompt })], None, max_tokens, None);
        }
        let sys = json!({ "role": "system", "content": [{ "type": "text", "text": system, "cache_control": { "type": "ephemeral" } }] });
        let mut b = self.body(&[sys, json!({ "role": "user", "content": prompt })], None, max_tokens, None);
        if let Some(o) = b.as_object_mut() {
            o.remove("cache_control");
        }
        b
    }

    /// One chat completion: cap check, retries for 429 and blips, ledger.
    pub async fn complete(&self, body: &Value, max_tokens: u32, secs: u64) -> std::result::Result<Completion, CallErr> {
        self.cap_check(body, max_tokens)?;
        let secs = secs.clamp(10, REQUEST_SECS_MAX);
        let mut rate_tries = 0u32;
        let mut blip_tries = 0u32;
        loop {
            self.sent.fetch_add(1, Ordering::SeqCst);
            let req = self.http.post(format!("{}/chat/completions", self.base)).bearer_auth(&self.key).header("X-Title", "SkillBridge").json(body).timeout(Duration::from_secs(secs));
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) if e.is_timeout() => return Err(CallErr::Transient(format!("OpenRouter request timed out after {secs} s"))),
                Err(e) if blip_tries < BLIP_RETRIES && (e.is_connect() || e.is_request()) => {
                    blip_tries += 1;
                    tokio::time::sleep(Duration::from_secs(5 * blip_tries as u64)).await;
                    continue;
                }
                Err(e) => return Err(CallErr::Transient(format!("OpenRouter request failed (timed out or unreachable): {}", e.without_url()))),
            };
            let status = resp.status().as_u16();
            let retry_after = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<f64>().ok()).filter(|x| x.is_finite() && *x >= 0.0).map(|x| x.ceil() as u64);
            let text = match resp.text().await {
                Ok(t) => t,
                Err(e) if e.is_timeout() => return Err(CallErr::Transient(format!("OpenRouter reply timed out after {secs} s"))),
                Err(e) => return Err(CallErr::Transient(format!("OpenRouter reply was cut (timed out?): {}", e.without_url()))),
            };
            let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "error": { "message": text.chars().take(200).collect::<String>() } }));
            if status == 200 {
                let (mut c, reported) = match parse_completion(&v) {
                    Ok(x) => x,
                    Err(e) => {
                        // An error inside a 200 can still have been billed.
                        if let Some(u) = v.get("usage") {
                            let (us, cost) = parse_usage(u);
                            self.record(&us, cost);
                        }
                        if let CallErr::Wall(_) = e {
                            self.record_pause(200, &e);
                        }
                        return Err(e);
                    }
                };
                c.cost = self.record(&c.usage, reported);
                return Ok(c);
            }
            if status == 429 && rate_tries < RATE_RETRIES {
                rate_tries += 1;
                let wait = retry_after.unwrap_or(5 * rate_tries as u64).min(RATE_WAIT_MAX_SECS);
                tokio::time::sleep(Duration::from_secs(wait.max(1))).await;
                continue;
            }
            if matches!(status, 408 | 502 | 503 | 504) && blip_tries < BLIP_RETRIES {
                blip_tries += 1;
                tokio::time::sleep(Duration::from_secs(retry_after.unwrap_or(5 * blip_tries as u64).min(RATE_WAIT_MAX_SECS))).await;
                continue;
            }
            let e = classify_http(status, &v, retry_after, now_s());
            if let CallErr::Wall(_) = e {
                self.record_pause(status, &e);
            }
            return Err(e);
        }
    }

    /// One reply, no tools (coop step, dry one-shot, Strong task).
    pub async fn ask(&self, system: &str, prompt: &str, max_tokens: Option<u32>, secs: u64) -> std::result::Result<(String, String, Usage), CallErr> {
        let mt = max_tokens.unwrap_or(self.cfg.max_tokens).min(self.cfg.max_tokens.max(64));
        let body = self.ask_body(system, prompt, mt);
        let mut c = self.complete(&body, mt, secs).await?;
        // An empty reply: the very same request once more (no prompt change);
        // a second empty reply in a row fails loud.
        let mut retries = 0u32;
        while is_empty_reply(&c) {
            if retries >= EMPTY_REPLY_RETRIES {
                self.note_empty("step", &c, "fail");
                let model = if c.model.is_empty() { self.cfg.model.clone() } else { c.model.clone() };
                return Err(CallErr::Other(empty_reply_error(&model, &c.finish)));
            }
            self.note_empty("step", &c, "retry");
            retries += 1;
            c = self.complete(&body, mt, secs).await?;
        }
        if c.content.trim().is_empty() {
            return Err(CallErr::Other(format!("OpenRouter: an empty reply (finish_reason {})", if c.finish.is_empty() { "?" } else { &c.finish })));
        }
        Ok((c.content, if c.model.is_empty() { self.cfg.model.clone() } else { c.model }, c.usage))
    }

    /// An agent-tools session: the same `/mcp-box/<token>` server and tools
    /// Claude Code uses, driven by an OpenRouter tool-calling loop. Emits the
    /// same stream events and ends with the same SessionEnd shape.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_session(&self, system: &str, mcp_url: &str, max_turns: usize, prompt: &str, secs: u64, stop: &AtomicBool, tx: &tokio::sync::mpsc::UnboundedSender<StreamEvent>) -> SessionEnd {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        let mcp = Mcp { http: &self.http, url: mcp_url };
        let tools = match mcp.open().await {
            Ok(t) => t,
            Err(why) => {
                let _ = tx.send(StreamEvent::Init { sb_connected: false, errors: vec![format!("skillbridge: {why}")] });
                return SessionEnd::cut("tools_unavailable", format!("the SkillBridge tool server isn't reachable: {why}"));
            }
        };
        let _ = tx.send(StreamEvent::Init { sb_connected: true, errors: vec![] });
        let oa_tools = Value::Array(tools.iter().map(to_openai_tool).collect());
        let session = mcp_url.rsplit('/').next().map(|t| format!("sb-{}", &t[..t.len().min(16)]));
        let mut messages = vec![json!({ "role": "system", "content": system }), json!({ "role": "user", "content": prompt })];
        let mut end = SessionEnd { model: self.cfg.model.clone(), ..Default::default() };
        let mut cost = 0.0;
        // Replies that wrote a tool call as text markup: nudges sent, and
        // whether the reply just before this one was nudged.
        let mut nudges = 0u32;
        let mut nudged_last = false;
        // Empty replies in a row (each one is sent again, same request).
        let mut empty_run = 0u32;
        for turn in 1..=max_turns.max(1) {
            if stop.load(Ordering::SeqCst) {
                return finish(end, cost, "stopped", true, "stopped by the player");
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return finish(end, cost, "timeout", true, &format!("the batch session passed its {} min cap", secs / 60));
            }
            let body = self.body(&messages, Some(&oa_tools), self.cfg.max_tokens, session.as_deref());
            let r = tokio::select! {
                r = self.complete(&body, self.cfg.max_tokens, left.as_secs().max(10)) => r,
                _ = wait_stop(stop) => return finish(end, cost, "stopped", true, "stopped by the player"),
            };
            let c = match r {
                Ok(c) => c,
                Err(CallErr::Cap(why)) => return finish(end, cost, "stopped", true, &why),
                Err(e) => {
                    if tokio::time::Instant::now() >= deadline {
                        return finish(end, cost, "timeout", true, &format!("the batch session passed its {} min cap", secs / 60));
                    }
                    return finish(end, cost, "error_during_execution", true, &e.text());
                }
            };
            end.turns = turn as u64;
            end.usage.add(&c.usage);
            cost += c.cost;
            if !c.model.is_empty() {
                end.model = c.model.clone();
            }
            if is_empty_reply(&c) {
                // Nothing to answer and nothing to run: not a final answer.
                // The same request again (the empty reply is not added to
                // the conversation); a second in a row fails loud.
                if empty_run >= EMPTY_REPLY_RETRIES {
                    self.note_empty("tools", &c, "fail");
                    let why = empty_reply_error(&end.model, &c.finish);
                    let _ = tx.send(StreamEvent::Text(format!("[tool loop] {why}")));
                    return finish(end, cost, "error_during_execution", true, &why);
                }
                self.note_empty("tools", &c, "retry");
                empty_run += 1;
                let _ = tx.send(StreamEvent::Text(format!("[tool loop] the model sent an empty reply (no text, no tool calls; finish_reason {}); retrying the same request ({empty_run}/{EMPTY_REPLY_RETRIES})", if c.finish.is_empty() { "?" } else { &c.finish })));
                continue;
            }
            empty_run = 0;
            if !c.content.trim().is_empty() {
                let _ = tx.send(StreamEvent::Text(c.content.clone()));
            }
            messages.push(c.message.clone());
            if c.tool_calls.is_empty() {
                // Tool-call markup in the text is not a final answer: one
                // corrective nudge, then fail loud. Never parsed into a call.
                if let Some(marker) = text_tool_markup(&c.content) {
                    if nudged_last || nudges >= MARKUP_NUDGES_MAX {
                        let why = format!(
                            "OpenRouter model_tool_protocol: {} wrote its tool call as text markup ({marker}) instead of a tool call via the tools API, {}; no tool ran, so the session fails here instead of ending as a final answer",
                            end.model,
                            if nudged_last { "again right after a corrective nudge".to_string() } else { format!("{} times in this session ({nudges} corrective nudges already sent)", nudges + 1) }
                        );
                        let _ = tx.send(StreamEvent::Text(format!("[tool loop] {why}")));
                        return finish(end, cost, "error_during_execution", true, &why);
                    }
                    nudges += 1;
                    nudged_last = true;
                    let _ = tx.send(StreamEvent::Text(format!("[tool loop] the model wrote its tool call as text markup ({marker}), not a tool call; no tool ran. Corrective nudge {nudges}/{MARKUP_NUDGES_MAX}: asking it to use the tools API and retrying")));
                    messages.push(json!({ "role": "user", "content": markup_nudge(marker) }));
                    continue;
                }
                if c.content.trim().is_empty() && c.finish == "length" {
                    return finish(end, cost, "error_during_execution", true, "OpenRouter: the reply hit max_tokens with no text");
                }
                end.text = c.content;
                return finish(end, cost, "success", false, "");
            }
            nudged_last = false;
            for call in &c.tool_calls {
                let id = call.get("id").and_then(Value::as_str).unwrap_or("call").to_string();
                let name = call.pointer("/function/name").and_then(Value::as_str).unwrap_or("").trim_start_matches(TOOL_PREFIX).to_string();
                let _ = tx.send(StreamEvent::ToolUse(format!("{TOOL_PREFIX}{name}")));
                let raw = call.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("{}");
                let args: std::result::Result<Value, String> = match raw.trim() {
                    "" => Ok(json!({})),
                    s => match serde_json::from_str::<Value>(s) {
                        Ok(v @ Value::Object(_)) => Ok(v),
                        Ok(_) => Err("the arguments were not a JSON object".into()),
                        Err(e) => Err(format!("the arguments were not JSON ({e})")),
                    },
                };
                let out = match args {
                    Ok(a) if tools.iter().any(|t| t.get("name").and_then(Value::as_str) == Some(name.as_str())) => {
                        let left = deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs().clamp(5, 200);
                        tokio::select! {
                            r = mcp.call(&name, &a, left) => r,
                            _ = wait_stop(stop) => return finish(end, cost, "stopped", true, "stopped by the player"),
                        }
                    }
                    Ok(_) => format!("error: unknown tool `{name}` (the tools are box_exec and verify_check)"),
                    Err(e) => format!("error: {e}"),
                };
                messages.push(json!({ "role": "tool", "tool_call_id": id, "content": out }));
            }
        }
        finish(end, cost, "error_max_turns", true, "")
    }
}

fn finish(mut end: SessionEnd, cost: f64, subtype: &str, is_error: bool, text: &str) -> SessionEnd {
    end.subtype = subtype.into();
    end.is_error = is_error;
    if !text.is_empty() {
        end.text = text.into();
    }
    end.cost_usd = cost;
    end
}

async fn wait_stop(stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// An MCP tool (`inputSchema`) as an OpenAI-style function tool.
pub fn to_openai_tool(t: &Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": t.get("name").cloned().unwrap_or(json!("")),
            "description": t.get("description").cloned().unwrap_or(json!("")),
            "parameters": t.get("inputSchema").cloned().unwrap_or(json!({ "type": "object", "properties": {} })),
        }
    })
}

/// A minimal streamable-HTTP MCP client for the box server (JSON answers).
struct Mcp<'a> {
    http: &'a reqwest::Client,
    url: &'a str,
}

impl Mcp<'_> {
    async fn rpc(&self, body: Value, secs: u64) -> std::result::Result<Option<Value>, String> {
        let r = self.http.post(self.url).header("accept", "application/json, text/event-stream").json(&body).timeout(Duration::from_secs(secs)).send().await.map_err(|e| e.without_url().to_string())?;
        let st = r.status().as_u16();
        if st == 202 {
            return Ok(None);
        }
        if st == 404 {
            return Err("this batch has ended (token closed)".into());
        }
        let v: Value = r.json().await.map_err(|e| format!("HTTP {st}: {}", e.without_url()))?;
        if st != 200 {
            return Err(format!("HTTP {st}: {}", v.pointer("/error/message").and_then(Value::as_str).unwrap_or("")));
        }
        Ok(Some(v))
    }

    /// initialize, initialized, tools/list.
    async fn open(&self) -> std::result::Result<Vec<Value>, String> {
        let init = self.rpc(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": super::gateway::PROTOCOL, "capabilities": {}, "clientInfo": { "name": "skillbridge-openrouter", "version": env!("CARGO_PKG_VERSION") } } }), 15).await?;
        if init.as_ref().and_then(|v| v.get("result")).is_none() {
            return Err("initialize was refused".into());
        }
        let _ = self.rpc(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), 15).await?;
        let list = self.rpc(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }), 15).await?.ok_or("tools/list had no answer")?;
        let tools = list.pointer("/result/tools").and_then(Value::as_array).cloned().ok_or("tools/list had no tools")?;
        if tools.is_empty() {
            return Err("the server lists no tools".into());
        }
        Ok(tools)
    }

    /// tools/call; the text the model gets back (errors included, as Claude
    /// Code would show them).
    async fn call(&self, name: &str, args: &Value, secs: u64) -> String {
        static ID: AtomicU64 = AtomicU64::new(10);
        let id = ID.fetch_add(1, Ordering::SeqCst);
        match self.rpc(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": args } }), secs).await {
            Ok(Some(v)) => {
                if let Some(e) = v.get("error") {
                    return format!("error: {}", e.get("message").and_then(Value::as_str).unwrap_or("tool error"));
                }
                let r = v.get("result").cloned().unwrap_or(Value::Null);
                let text: Vec<String> = r.get("content").and_then(Value::as_array).into_iter().flatten().filter_map(|c| c.get("text").and_then(Value::as_str).map(String::from)).collect();
                let t = text.join("\n");
                if r.get("isError").and_then(Value::as_bool) == Some(true) {
                    format!("error: {t}")
                } else {
                    t
                }
            }
            Ok(None) => "error: the tool server sent no answer".into(),
            Err(e) => format!("error: the tool call failed: {e}"),
        }
    }
}

// ------------------------------------------------------------------ the active run

/// A miner log line, worded for the backend this run is on. While an
/// OpenRouter run is active, a usage-wall line never says "Claude usage"
/// (the shared v1/v2 wall paths were written for Claude) and always names
/// OpenRouter, so a Claude-only usage pause ignores it.
/// Any other line, and every line with no OpenRouter run, is unchanged.
pub fn word_wall_line(line: String) -> String {
    if active().is_none() {
        return line;
    }
    reword_wall(line)
}

/// `word_wall_line` for a run on OpenRouter (tests call it directly).
pub fn reword_wall(line: String) -> String {
    if !names_usage_limit(&line) || line.to_lowercase().contains("openrouter") {
        return line;
    }
    let l = line.replace("Claude AI usage", "OpenRouter usage").replace("Claude usage", "OpenRouter usage");
    if l.to_lowercase().contains("openrouter") {
        l
    } else {
        format!("{l} (OpenRouter backend)")
    }
}

/// The words a usage-wall line carries, whichever backend hit it.
pub fn names_usage_limit(line: &str) -> bool {
    let l = line.to_lowercase();
    l.contains("usage limit") || l.contains("ran out of claude usage") || l.contains("out of usage credits") || l.contains("weekly limit")
}

static ACTIVE: LazyLock<Mutex<Option<Arc<OrRun>>>> = LazyLock::new(|| Mutex::new(None));

/// Set while a job that asked for `backend: "openrouter"` runs; cleared only
/// when the outermost job ends (`end_job`) or the next job starts without it.
/// While it is set, every Claude entry point refuses (`claude_refusal`): an
/// OpenRouter run fails loud rather than ever falling back to Claude, even
/// if its backend went missing mid-run.
static PINNED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
tokio::task_local! {
    /// Tests: a backend scoped to one test task, so parallel tests never see it.
    static TEST_SCOPE: TestScope;
}

/// Tests: the scoped backend (None: the run is pinned but its backend is
/// missing) and how many Claude calls were refused inside the scope.
#[cfg(test)]
#[derive(Clone)]
pub struct TestScope {
    pub run: Option<Arc<OrRun>>,
    pub refused: Arc<AtomicU64>,
}

/// Tests: run `f` as a job pinned to OpenRouter (`scope.run`), seen only by
/// this task.
#[cfg(test)]
pub async fn test_scope<F: std::future::Future>(scope: TestScope, f: F) -> F::Output {
    TEST_SCOPE.scope(scope, f).await
}

/// The run's OpenRouter backend, when the running job turned it on.
pub fn active() -> Option<Arc<OrRun>> {
    #[cfg(test)]
    if let Ok(r) = TEST_SCOPE.try_with(|s| s.run.clone()) {
        return r;
    }
    ACTIVE.lock().ok().and_then(|a| a.clone())
}

/// Is the running job pinned to the OpenRouter backend?
pub fn pinned() -> bool {
    #[cfg(test)]
    if TEST_SCOPE.try_with(|_| ()).is_ok() {
        return true;
    }
    PINNED.load(Ordering::SeqCst)
}

/// Every Claude entry point (Claude Code one-shots and agent sessions, the
/// Strong tier's Claude Code and Claude API paths, the tools check) asks
/// this first. Some(error): the run's backend is OpenRouter, so Claude is
/// not called and the stage fails loud with this error instead.
pub fn claude_refusal(what: &str) -> Option<String> {
    if !pinned() {
        return None;
    }
    #[cfg(test)]
    let _ = TEST_SCOPE.try_with(|s| s.refused.fetch_add(1, Ordering::SeqCst));
    Some(format!(
        "backend=openrouter: SkillBridge never calls Claude on this run, so the {what} was refused ({})",
        if active().is_some() { "a stage tried to bypass the run's OpenRouter backend" } else { "the run's OpenRouter backend is missing" }
    ))
}

/// Where a run's ledger goes: `<workspaces>/.dos/v2/openrouter/<run>.json`
/// (outside every library).
pub fn report_path(root: &Path, run: &str) -> PathBuf {
    root.join(".dos").join("v2").join("openrouter").join(format!("{run}.json"))
}

/// Turns the backend on for the job about to run (None: Claude, as before).
/// Only the outermost job calls this (a REPLAY's own mining and coverage
/// jobs keep the backend their REPLAY turned on).
pub async fn activate(cfg: Option<OrCfg>, root: &Path, slug: &str) -> std::result::Result<Option<Arc<OrRun>>, String> {
    deactivate();
    PINNED.store(cfg.is_some(), Ordering::SeqCst);
    let Some(cfg) = cfg else { return Ok(None) };
    let cfg = with_cartridge_model(cfg, &super::runconfig::load_or_default(root, slug));
    let slug: String = slug.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(60).collect();
    let run = format!("{}-{slug}", now_s());
    let r = Arc::new(OrRun::new(cfg, &run, Some(report_path(root, &run)), true).await?);
    r.save();
    if let Ok(mut a) = ACTIVE.lock() {
        *a = Some(r.clone());
    }
    Ok(Some(r))
}

/// The run's model: the one the run named, else the cartridge run config's
/// `openrouter_model` (a valid id), else DEFAULT_MODEL (already set).
pub fn with_cartridge_model(mut cfg: OrCfg, rc: &super::runconfig::RunConfig) -> OrCfg {
    if !cfg.model_given {
        if let Some(m) = rc.openrouter_model.as_deref().map(str::trim).filter(|m| model_id_ok(m)) {
            cfg.model = m.to_string();
        }
    }
    cfg
}

/// The outermost job ended: the pin is released and the backend turned off;
/// returns the finished run's ledger.
pub fn end_job() -> Option<Ledger> {
    PINNED.store(false, Ordering::SeqCst);
    deactivate()
}

/// Turns it off (end of the job); returns the finished run's ledger.
pub fn deactivate() -> Option<Ledger> {
    let r = ACTIVE.lock().ok().and_then(|mut a| a.take())?;
    r.save();
    Some(r.ledger())
}

/// The breaker id a run's Strong tier uses (Claude Code's wall never parks
/// an OpenRouter run, and the other way round).
pub const BREAKER: &str = "openrouter";

// ------------------------------------------------------------------ smoke

/// A tiny real call that proves the wire, the cost accounting and the cap.
/// Only into a shadow library `.skill-library-or-<x>` (its reports/ folder).
pub async fn smoke(root: &Path, lib: &str, model: Option<String>, cap_usd: f64) -> std::result::Result<Value, String> {
    if !lib.starts_with(".skill-library-or-") || !lib[18..].chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') || lib.len() <= 18 {
        return Err("the smoke runs only in a shadow library .skill-library-or-<a-z0-9->".into());
    }
    let reports = root.join(lib).join("reports");
    std::fs::create_dir_all(&reports).map_err(|e| format!("reports dir: {e}"))?;
    // Room for a reasoning model's thinking before its tool call (DeepSeek).
    const SMOKE_MAX: u32 = 1024;
    let cfg = OrCfg::from_args(Some("openrouter"), model, Some(cap_usd), Some(SMOKE_MAX))?.ok_or("no config")?;
    let run = OrRun::new(cfg.clone(), "smoke", Some(reports.join("openrouter-smoke-ledger.json")), false).await?;
    run.set_vein("smoke:wire");
    let p = run.prices().ok_or("no prices")?;
    let tools = Value::Array(super::boxtool::tool_list().as_array().cloned().unwrap_or_default().iter().map(to_openai_tool).collect());
    let msgs = [json!({ "role": "system", "content": "You are a wiring test. Answer only with a tool call." }), json!({ "role": "user", "content": "Call the box_exec tool exactly once with the command `echo sb-smoke`." })];
    let body = run.body(&msgs, Some(&tools), SMOKE_MAX, Some("sb-smoke"));
    let worst = run.worst_case(&body, SMOKE_MAX);
    let c = run.complete(&body, SMOKE_MAX, 90).await.map_err(|e| e.text())?;
    let call = c.tool_calls.first().cloned().unwrap_or(Value::Null);
    let led = run.ledger();
    let recomputed = p.cost(&c.usage);
    // The cap: a run that has already spent its cap sends nothing more.
    let full = OrRun::new(OrCfg { cap_usd: Some(led.total.cost_usd.max(1e-9)), ..cfg.clone() }, "smoke-cap", None, false).await?;
    if let Ok(mut l) = full.ledger.lock() {
        l.total.cost_usd = led.total.cost_usd.max(1e-9);
    }
    let capped = full.complete(&body, SMOKE_MAX, 30).await;
    // And a run with room left, but less than this call's worst case.
    let tight = OrRun::new(OrCfg { cap_usd: Some((worst / 2.0).max(1e-9)), ..cfg.clone() }, "smoke-tight", None, false).await?;
    let tight_r = tight.complete(&body, SMOKE_MAX, 30).await;
    let report = json!({
        "ok": !c.tool_calls.is_empty() && led.total.calls == 1 && matches!(capped, Err(CallErr::Cap(_))) && full.sent() == 0 && matches!(tight_r, Err(CallErr::Cap(_))) && tight.sent() == 0 && led.total.cost_usd <= cap_usd,
        "model_asked": cfg.model,
        "model_served": c.model,
        "finish_reason": c.finish,
        "tool_call": { "id": call.get("id"), "name": call.pointer("/function/name"), "arguments": call.pointer("/function/arguments"), "arguments_parse_as_object": call.pointer("/function/arguments").and_then(Value::as_str).and_then(|a| serde_json::from_str::<Value>(a).ok()).is_some_and(|v| v.is_object()) },
        "reasoning": { "returned": c.message.get("reasoning").is_some() || c.message.get("reasoning_details").is_some(), "details_kept_for_echo": c.message.get("reasoning_details").map(|d| d.as_array().map(|a| a.len()).unwrap_or(1)), "reasoning_tokens": c.reasoning_tokens },
        "echo_message_keys": c.message.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()),
        "usage": { "fresh_input": c.usage.input, "cache_read": c.usage.cache_read, "cache_write": c.usage.cache_create, "output": c.usage.output },
        "cost_reported_usd": led.total.cost_usd,
        "cost_from_prices_usd": recomputed,
        "cost_estimated_calls": led.cost_estimated_calls,
        "worst_case_usd": worst,
        "cap_usd": cap_usd,
        "requests_sent": run.sent(),
        "per_vein": led.per_vein,
        "cap_test_spent_run": { "refused": matches!(capped, Err(CallErr::Cap(_))), "requests_sent": full.sent(), "reason": capped.err().map(|e| e.text()) },
        "cap_test_worst_case": { "cap_usd": (worst / 2.0).max(1e-9), "refused": matches!(tight_r, Err(CallErr::Cap(_))), "requests_sent": tight.sent(), "reason": tight_r.err().map(|e| e.text()) },
        "prices_per_mtok": { "input": p.input * 1e6, "output": p.output * 1e6, "cache_read": p.cache_read * 1e6, "cache_write": p.cache_write * 1e6 },
        "at": now_s(),
    });
    let _ = std::fs::write(reports.join("openrouter-smoke.json"), serde_json::to_vec_pretty(&report).unwrap_or_default());
    Ok(report)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::taskroute::{classify, ErrClass};
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn config_is_off_by_default_and_checked() {
        assert_eq!(OrCfg::from_args(None, None, None, None), Ok(None));
        assert_eq!(OrCfg::from_args(Some("claude"), None, None, None), Ok(None));
        assert!(OrCfg::from_args(None, Some("x/y".into()), None, None).is_err(), "openrouter keys without the backend are refused");
        assert!(OrCfg::from_args(Some("gpt"), None, None, None).is_err());
        let c = OrCfg::from_args(Some("OpenRouter"), None, None, None).unwrap().unwrap();
        assert_eq!((c.model.as_str(), c.cap_usd, c.max_tokens), (DEFAULT_MODEL, None, DEFAULT_MAX_TOKENS), "no cap unless asked");
        let c = OrCfg::from_args(Some("openrouter"), Some("deepseek/deepseek-v4-pro".into()), Some(12.5), Some(10)).unwrap().unwrap();
        assert_eq!((c.cap_usd, c.max_tokens), (Some(12.5), 64));
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(OrCfg::from_args(Some("openrouter"), None, Some(bad), None).is_err());
        }
        assert!(OrCfg::from_args(Some("openrouter"), Some("no slash".into()), None, None).is_err());
        // Serialized without a cap key when there is none.
        assert!(!serde_json::to_string(&OrCfg::from_args(Some("openrouter"), None, None, None).unwrap().unwrap()).unwrap().contains("cap_usd"));
    }

    #[test]
    fn prices_take_the_worst_tier_for_the_cap() {
        let m = json!({ "data": [{ "id": "anthropic/claude-haiku-5.5", "pricing": { "prompt": "0.0000001", "completion": "0.0000005", "input_cache_read": "0.00000001", "input_cache_write": "0.000000125", "overrides": [{ "min_prompt_tokens": 100000, "prompt": "0.0000005", "completion": "0.0000025" }] } }, { "id": "x/y", "pricing": { "prompt": "0.000001", "completion": "0.000002" } }] });
        let p = parse_prices(&m, "anthropic/claude-haiku-5.5").unwrap();
        assert_eq!((p.input, p.output, p.cache_read, p.cache_write), (1e-7, 5e-7, 1e-8, 1.25e-7));
        assert_eq!((p.worst_input, p.worst_output), (5e-7, 2.5e-6));
        let q = parse_prices(&m, "x/y").unwrap();
        assert_eq!((q.cache_read, q.cache_write), (1e-6, 1e-6), "no cache price: the input price");
        assert!(parse_prices(&m, "nope/x").is_none());
        let u = Usage { input: 1000, cache_read: 2000, cache_create: 100, output: 50 };
        assert!((p.cost(&u) - (1000.0 * 1e-7 + 2000.0 * 1e-8 + 100.0 * 1.25e-7 + 50.0 * 5e-7)).abs() < 1e-12);
    }

    #[test]
    fn usage_maps_to_fresh_cached_and_written() {
        let (u, c) = parse_usage(&json!({ "prompt_tokens": 10339, "completion_tokens": 60, "prompt_tokens_details": { "cached_tokens": 10000, "cache_write_tokens": 300 }, "cost": 0.0123 }));
        assert_eq!(u, Usage { input: 39, cache_read: 10000, cache_create: 300, output: 60 });
        assert_eq!(u.all_input(), 10339);
        assert_eq!(c, Some(0.0123));
        assert_eq!(parse_usage(&json!({ "prompt_tokens": 5 })).1, None);
    }

    #[test]
    fn walls_pause_like_the_claude_limit_and_blips_cool() {
        let now = 1_797_000_000;
        let e = classify_http(402, &json!({ "error": { "code": 402, "message": "Insufficient credits" } }), None, now);
        assert!(matches!(e, CallErr::Wall(_)));
        assert_eq!(classify(&e.text()), ErrClass::Wall(None));
        let k = classify_http(403, &json!({ "error": { "code": 403, "message": "Budget limit exceeded (key limit). $50.00 of $50.00 used; resets 2026-12-18T09:00:00.000Z.", "metadata": { "limit_source": "openrouter_key_limit", "resets_at": "2026-12-18T09:00:00.000Z" } } }), None, now);
        assert_eq!(classify(&k.text()), ErrClass::Wall(Some(1_797_584_400)));
        let r = classify_http(429, &json!({ "error": { "message": "Rate limit exceeded" } }), Some(60), now);
        assert_eq!(classify(&r.text()), ErrClass::Wall(Some(now + 60)));
        let o = classify_http(503, &json!({ "error": { "message": "no provider" } }), None, now);
        assert_eq!(classify(&o.text()), ErrClass::Transient);
        assert!(matches!(classify_http(403, &json!({ "error": { "message": "moderation" } }), None, now), CallErr::Other(_)));
        assert!(matches!(classify_http(401, &json!({}), None, now), CallErr::Other(_)));
        // Mid-generation errors inside a 200.
        let mid = parse_completion(&json!({ "error": { "code": 402, "message": "credits" } }));
        assert!(matches!(mid, Err(CallErr::Wall(_))));
        assert_eq!(iso_epoch("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_epoch("2026-12-18T09:00:00.000Z"), Some(1_797_584_400));
    }

    #[test]
    fn completions_parse_text_and_tool_calls() {
        let v = json!({ "model": "anthropic/claude-sonnet-5.5", "choices": [{ "finish_reason": "tool_calls", "message": { "role": "assistant", "content": null, "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "box_exec", "arguments": "{\"command\":\"ls\"}" } }] } }], "usage": { "prompt_tokens": 100, "completion_tokens": 9, "cost": 0.001 } });
        let (c, cost) = parse_completion(&v).unwrap();
        assert_eq!((c.tool_calls.len(), c.content.as_str(), c.finish.as_str(), cost), (1, "", "tool_calls", Some(0.001)));
        let t = to_openai_tool(&super::super::boxtool::tool_list()[0]);
        assert_eq!(t["function"]["name"], "box_exec");
        assert_eq!(t["function"]["parameters"]["required"][0], "command");
    }

    // ---------------- a local HTTP stand-in for OpenRouter + the REAL box MCP handler

    pub(crate) struct Fake {
        pub(crate) replies: Mutex<Vec<(u16, Value)>>,
        pub(crate) chat_bodies: Mutex<Vec<Value>>,
    }

    async fn read_req(s: &mut tokio::net::TcpStream) -> Option<(String, String, Vec<u8>)> {
        let mut buf = vec![];
        let mut tmp = [0u8; 8192];
        loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..i]).to_string();
                let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|x| x.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                while buf.len() < i + 4 + len {
                    let n = s.read(&mut tmp).await.ok()?;
                    if n == 0 {
                        return None;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let mut first = head.lines().next().unwrap_or("").split_whitespace();
                let (m, p) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
                return Some((m, p, buf[i + 4..i + 4 + len].to_vec()));
            }
            let n = s.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
    }

    pub(crate) async fn serve(fake: Arc<Fake>) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let fake = fake.clone();
                tokio::spawn(async move {
                    while let Some((m, p, body)) = read_req(&mut s).await {
                        let (st, out): (u16, Value) = if p.ends_with("/models") {
                            (200, json!({ "data": [{ "id": "anthropic/claude-sonnet-5.5", "pricing": { "prompt": "0.000002", "completion": "0.00001", "input_cache_read": "0.0000001", "input_cache_write": "0.0000025" } }] }))
                        } else if p.ends_with("/chat/completions") && m == "POST" {
                            fake.chat_bodies.lock().unwrap().push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                            let mut r = fake.replies.lock().unwrap();
                            if r.is_empty() {
                                (500, json!({ "error": { "message": "no scripted reply" } }))
                            } else {
                                r.remove(0)
                            }
                        } else if let Some(tok) = p.strip_prefix("/mcp-box/") {
                            match super::super::boxtool::handle(tok, true, &body).await {
                                super::super::boxtool::Reply::Json(v) => (200, v),
                                super::super::boxtool::Reply::Accepted => (202, Value::Null),
                                super::super::boxtool::Reply::NotFound => (404, Value::Null),
                                _ => (400, Value::Null),
                            }
                        } else {
                            (404, Value::Null)
                        };
                        let b = if out.is_null() { String::new() } else { out.to_string() };
                        let resp = format!("HTTP/1.1 {st} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{b}", b.len());
                        if s.write_all(resp.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    pub(crate) fn run_on(base: &str, cap: Option<f64>) -> OrRun {
        OrRun {
            cfg: OrCfg { model: "anthropic/claude-sonnet-5.5".into(), cap_usd: cap, max_tokens: 1000, model_given: true },
            base: format!("{base}/api/v1"),
            key: "test-key".into(),
            prices: Some(Prices { input: 2e-6, output: 1e-5, cache_read: 1e-7, cache_write: 2.5e-6, worst_input: 2.5e-6, worst_output: 1e-5 }),
            http: reqwest::Client::new(),
            ledger: Mutex::new(Ledger::default()),
            report: None,
            sent: AtomicU64::new(0),
            stop_miner_on_cap: false,
        }
    }

    fn tool_reply(cmd: &str, cost: f64) -> (u16, Value) {
        (200, json!({ "model": "anthropic/claude-sonnet-5.5", "choices": [{ "finish_reason": "tool_calls", "message": { "role": "assistant", "content": "Reading the help.", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "box_exec", "arguments": json!({ "command": cmd }).to_string() } }] } }], "usage": { "prompt_tokens": 1200, "completion_tokens": 30, "prompt_tokens_details": { "cached_tokens": 1000, "cache_write_tokens": 0 }, "cost": cost } }))
    }

    /// The loop drives the real box MCP handler: initialize, tools/list, a
    /// box_exec through `boxtool::handle` (the token's box doesn't exist here,
    /// so the tool answers with the box error, as it would to Claude Code),
    /// the tool result goes back to the model, and the final JSON ends it.
    fn step_reply(n: usize) -> (u16, Value) {
        (200, json!({ "model": DEFAULT_MODEL, "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": format!("{{\"say\":\"stage {n}\",\"done\":true}}") } }], "usage": { "prompt_tokens": 100, "completion_tokens": 10, "cost": 0.00001 } }))
    }

    /// Backend fix: with `backend: "openrouter"`, every model-calling stage
    /// reaches OpenRouter and none reaches Claude. Stages and their calls:
    /// prospect/describe (Describe), mine wet steps (WetVein, coop step),
    /// P2 dry/enrich (DryDraft, Claude Code one-shots), gap loop and
    /// fix/replan (WetVein steps, RepairVerify), verify repair
    /// (RepairVerify), triage (TriageFail). Each Claude entry point counts
    /// a refusal in the scope, so the test fails if any stage tries Claude.
    /// Then the original bug (the run's backend lost mid-run): every Claude
    /// entry point refuses, fail loud, and nothing is spawned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_stage_calls_claude_when_backend_is_openrouter() {
        use super::super::taskroute::{self as tr, TaskKind, Tier};
        let kinds = [TaskKind::Describe, TaskKind::WetVein, TaskKind::DryDraft, TaskKind::RepairVerify, TaskKind::TriageFail];
        let n_calls = 4 + kinds.len();
        let fake = Arc::new(Fake { replies: Mutex::new((0..n_calls).map(step_reply).collect()), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let mut run = run_on(&base, None);
        run.cfg.model = DEFAULT_MODEL.into();
        let run = Arc::new(run);
        let refused = Arc::new(AtomicU64::new(0));
        let (sup, _rx) = crate::mcp_bus::Supervisor::new(PathBuf::from("/bin/true"), vec![]);
        let kernel = crate::kernel::Kernel::new(crate::kernel::Router::with_defaults(), sup, Arc::new(|_| {}), Duration::ZERO);
        tr::close(BREAKER);
        let scope = TestScope { run: Some(run.clone()), refused: refused.clone() };
        let k = kernel.clone();
        test_scope(scope, async move {
            assert!(pinned() && active().is_some());
            assert!(super::super::claude_code::model_ready().await, "the run's backend is the Strong tier");
            assert_eq!(tr::strong_breaker(), BREAKER, "an OpenRouter wall never parks Claude, nor the other way round");
            assert_eq!(super::super::claude_code::strong_label(), format!("openrouter {DEFAULT_MODEL}"), "the call log names OpenRouter, not claude-code");
            // P2 dry batch / enrich one-shots (claude_code::ask*).
            let (t, _) = super::super::claude_code::ask("sys", "p2 dry batch").await.unwrap();
            assert!(t.contains("stage"), "{t}");
            let (_, _, u) = super::super::claude_code::ask_within_usage("sys", "p2 enrich", 30).await.unwrap();
            assert_eq!(u.output, 10);
            // Mine / gap / fix wet steps (coop, routed and direct).
            let st = super::super::coop::step_routed_with(&k, "hf-test", "sys", "wet step", true).await.unwrap();
            assert!(st.done);
            let (st, _) = super::super::coop::step_claude_code_with("sys", "wet step (v1 path)").await.unwrap();
            assert!(st.done);
            // Every routed task kind at the Strong tier.
            for kind in kinds {
                let r = tr::ask(&k, "hf-test", kind, Some(Tier::Strong), "sys", "task", 200, 30).await.unwrap_or_else(|e| panic!("{kind:?}: {e}"));
                assert!(r.model.starts_with("OpenRouter · "), "{kind:?} went to {}", r.model);
            }
        })
        .await;
        assert_eq!(refused.load(Ordering::SeqCst), 0, "a stage tried Claude on an OpenRouter run");
        assert_eq!(fake.chat_bodies.lock().unwrap().len(), n_calls, "every stage's call reached OpenRouter");
        assert_eq!(run.ledger().total.calls as usize, n_calls);

        // The original bug: the run is pinned to OpenRouter but its backend
        // is gone (a nested job turned it off). Claude is never called.
        let lost = TestScope { run: None, refused: refused.clone() };
        let k = kernel.clone();
        test_scope(lost, async move {
            assert!(pinned() && active().is_none());
            assert!(super::super::claude_code::model_ready().await, "pinned: the stage reaches the refusal, not the router's model");
            let e = super::super::claude_code::ask_within("sys", "p2", 5).await.unwrap_err().to_string();
            assert!(e.contains("backend=openrouter") && e.contains("missing"), "{e}");
            let e = super::super::claude_code::ask_within_usage("sys", "p2", 5).await.unwrap_err().to_string();
            assert!(e.contains("backend=openrouter"), "{e}");
            for kind in kinds {
                let e = tr::ask(&k, "hf-test", kind, Some(Tier::Strong), "sys", "task", 200, 5).await.unwrap_err().to_string();
                assert!(e.contains("backend=openrouter"), "{kind:?}: {e}");
            }
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let stop = AtomicBool::new(false);
            let end = super::super::claude_code::run_session(Path::new("/nonexistent/claude"), &[], &std::env::temp_dir().join("hf-test-cwd"), "goal", 5, &stop, &tx).await;
            assert!(end.is_error && end.text.contains("backend=openrouter") && !end.text.contains("didn't start"), "no Claude process was even tried: {}", end.text);
        })
        .await;
        assert_eq!(refused.load(Ordering::SeqCst), 3 + kinds.len() as u64);
        assert_eq!(fake.chat_bodies.lock().unwrap().len(), n_calls, "nothing more was sent");
        // Outside a pinned job nothing is refused (Claude runs unchanged).
        assert!(claude_refusal("x").is_none(), "no job is pinned outside the scope");
        assert_eq!(super::super::claude_code::strong_label(), "claude-code", "Claude runs log as before");
    }

    /// The default wet path (one JSON step per call, no tools API) on
    /// OpenRouter: the smoke's DSML reply becomes a step with nothing to run,
    /// done, and the markup in `say`, which is what the step loop's nudge
    /// detects (miner::markup_step). Real coop parser, real OpenRouter client.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn step_path_dsml_reply_reaches_the_loop_as_markup() {
        let fake = Arc::new(Fake { replies: Mutex::new(vec![markup_reply(SMOKE_DSML)]), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let mut run = run_on(&base, None);
        run.cfg.model = DEFAULT_MODEL.into();
        let refused = Arc::new(AtomicU64::new(0));
        let (sup, _rx) = crate::mcp_bus::Supervisor::new(PathBuf::from("/bin/true"), vec![]);
        let kernel = crate::kernel::Kernel::new(crate::kernel::Router::with_defaults(), sup, Arc::new(|_| {}), Duration::ZERO);
        super::super::taskroute::close(BREAKER);
        let k = kernel.clone();
        let st = test_scope(TestScope { run: Some(Arc::new(run)), refused: refused.clone() }, async move { super::super::coop::step_routed_with(&k, "dsml-step", "sys", "wet step", true).await.unwrap() }).await;
        assert!(st.run.is_none() && st.done, "{st:?}");
        assert_eq!(text_tool_markup(&st.say), Some("|dsml|"), "{}", st.say);
        assert_eq!(refused.load(Ordering::SeqCst), 0);
        assert_eq!(fake.chat_bodies.lock().unwrap().len(), 1);
    }

    /// Flag veins: the one grouping call goes to the run's OpenRouter model
    /// on backend=openrouter, never Claude; a lost backend is refused and the
    /// grouping falls back in order (logged), still without Claude.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flag_grouping_call_uses_openrouter_never_claude() {
        let help = "@@BIN tune\noptions:\n  --a1 x\n  --a2 x\n  --a3 x\n  --a4 x\n  --b1 x\n  --b2 x\n  --b3 x\n  --b4 x\n";
        let reply = "{\"groups\":[{\"name\":\"A\",\"flags\":[\"--a1\",\"--a2\",\"--a3\",\"--a4\"]},{\"name\":\"B\",\"flags\":[\"--b1\",\"--b2\",\"--b3\",\"--b4\"]}]}";
        let fake = Arc::new(Fake { replies: Mutex::new(vec![(200, json!({ "model": DEFAULT_MODEL, "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": reply } }], "usage": { "prompt_tokens": 300, "completion_tokens": 60, "cost": 0.00002 } }))]), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let mut run = run_on(&base, None);
        run.cfg.model = DEFAULT_MODEL.into();
        let run = Arc::new(run);
        let refused = Arc::new(AtomicU64::new(0));
        let (sup, _rx) = crate::mcp_bus::Supervisor::new(PathBuf::from("/bin/true"), vec![]);
        let kernel = crate::kernel::Kernel::new(crate::kernel::Router::with_defaults(), sup, Arc::new(|_| {}), Duration::ZERO);
        super::super::taskroute::close(BREAKER);
        let k = kernel.clone();
        let (g, log) = test_scope(TestScope { run: Some(run.clone()), refused: refused.clone() }, async move { super::super::miner::group_flags(help, &[], |p| { let k = k.clone(); async move { super::super::miner::flag_group_ask(&k, "fg-test", &p).await } }).await }).await;
        assert_eq!(refused.load(Ordering::SeqCst), 0, "no Claude attempt");
        let bodies = fake.chat_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1, "one call, to OpenRouter");
        assert_eq!(bodies[0]["model"], DEFAULT_MODEL);
        assert!(bodies[0]["messages"][1]["content"].as_str().unwrap().contains("--b4"));
        assert_eq!(run.ledger().total.calls, 1, "in the run's ledger");
        assert_eq!(g.iter().map(|x| (x.slug.as_str(), x.source.as_str())).collect::<Vec<_>>(), vec![("a", "model"), ("b", "model")], "{log:?}");
        // The backend lost mid-run: refused (fail loud), never Claude.
        let k = kernel.clone();
        let (g, log) = test_scope(TestScope { run: None, refused: refused.clone() }, async move { super::super::miner::group_flags(help, &[], |p| { let k = k.clone(); async move { super::super::miner::flag_group_ask(&k, "fg-test", &p).await } }).await }).await;
        assert!(log[0].contains("FLAG GROUPING FAILED") && log[0].contains("backend=openrouter"), "{log:?}");
        assert_eq!(g.len(), 1, "8 flags in order: one group of 8");
        assert_eq!(fake.chat_bodies.lock().unwrap().len(), 1, "nothing more sent");
    }

    #[tokio::test]
    async fn session_is_a_real_tool_loop_against_the_box_server() {
        let fake = Arc::new(Fake { replies: Mutex::new(vec![tool_reply("rea --help", 0.002), (200, json!({ "model": "anthropic/claude-sonnet-5.5", "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": "{\"say\":\"1 vein, 0 skills\",\"done\":true}" } }], "usage": { "prompt_tokens": 1300, "completion_tokens": 12, "cost": 0.003 } }))]), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let d = std::env::temp_dir().join(format!("dos-or-loop-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let wm = crate::workspace::WorkspaceManager::new(&d).unwrap();
        let sb = super::super::SandboxManager::new(&wm, Arc::new(|_| {}));
        let tok = super::super::boxtool::open(super::super::boxtool::BoxCtx { sandbox: sb, box_id: "no-such-box".into(), slug: "x".into(), out_skills: d.clone(), max_calls: 5 });
        let run = run_on(&base, None);
        run.set_vein("cmd a");
        let stop = AtomicBool::new(false);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let end = run.run_session("SYS", &tok.url(&base), 10, "GOAL", 60, &stop, &tx).await;
        assert_eq!((end.subtype.as_str(), end.is_error, end.turns), ("success", false, 2), "{end:?}");
        assert_eq!(end.text, "{\"say\":\"1 vein, 0 skills\",\"done\":true}");
        assert_eq!(end.usage, Usage { input: 1500, cache_read: 1000, cache_create: 0, output: 42 });
        assert!((end.cost_usd - 0.005).abs() < 1e-12);
        assert_eq!(tok.calls(), 1, "the box_exec went through the box server (its turn is recorded there)");
        drop(tx);
        let mut ev = vec![];
        while let Some(e) = rx.recv().await {
            ev.push(e);
        }
        assert_eq!(ev[0], StreamEvent::Init { sb_connected: true, errors: vec![] });
        assert!(ev.contains(&StreamEvent::ToolUse("mcp__skillbridge__box_exec".into())));
        assert!(ev.contains(&StreamEvent::Text("Reading the help.".into())));
        let bodies = fake.chat_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        let names: Vec<&str> = bodies[0]["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["box_exec", "verify_check"], "the box server's own two tools");
        assert_eq!(bodies[0]["cache_control"]["type"], "ephemeral");
        let msgs = bodies[1]["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4, "system, goal, assistant tool call, tool result");
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "c1");
        assert!(msgs[3]["content"].as_str().unwrap().contains("box stopped answering"), "the box server's answer went back to the model: {}", msgs[3]["content"]);
        let led = run.ledger();
        assert_eq!(led.total.calls, 2);
        assert_eq!(led.per_vein["cmd a"].completion_tokens, 42);
        assert!(run.vein_line("cmd a").unwrap().contains("$0.0050"));
        // A closed token: the server isn't reachable -> tools_unavailable.
        let url = tok.url(&base);
        drop(tok);
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        let e2 = run.run_session("SYS", &url, 10, "GOAL", 60, &stop, &tx2).await;
        assert_eq!(e2.subtype, "tools_unavailable");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn turn_cap_402_wall_and_spend_cap() {
        let fake = Arc::new(Fake { replies: Mutex::new(vec![tool_reply("a", 0.001), tool_reply("b", 0.001), (402, json!({ "error": { "code": 402, "message": "Insufficient credits" } }))]), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let d = std::env::temp_dir().join(format!("dos-or-cap-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let wm = crate::workspace::WorkspaceManager::new(&d).unwrap();
        let sb = super::super::SandboxManager::new(&wm, Arc::new(|_| {}));
        let open = || super::super::boxtool::open(super::super::boxtool::BoxCtx { sandbox: sb.clone(), box_id: "nb".into(), slug: "x".into(), out_skills: d.clone(), max_calls: 5 });
        let run = run_on(&base, None);
        let stop = AtomicBool::new(false);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let t1 = open();
        let e = run.run_session("S", &t1.url(&base), 2, "G", 60, &stop, &tx).await;
        assert_eq!((e.subtype.as_str(), e.turns), ("error_max_turns", 2));
        // 402 -> the session errors with wall text (paused like the Claude limit).
        let tok = open();
        let w = run.run_session("S", &tok.url(&base), 5, "G", 60, &stop, &tx).await;
        assert_eq!(w.subtype, "error_during_execution");
        assert_eq!(classify(&w.text), ErrClass::Wall(None));
        assert_eq!(run.ledger().pauses.len(), 1);
        assert_eq!(run.ledger().pauses[0].status, 402);
        // Cap: a run whose cap can't fit the next call's worst case sends nothing.
        let capped = run_on(&base, Some(0.0001));
        let before = fake.chat_bodies.lock().unwrap().len();
        let c = capped.run_session("S", &tok.url(&base), 5, "G", 60, &stop, &tx).await;
        assert_eq!(c.subtype, "stopped", "stops cleanly");
        assert!(c.text.contains("spend cap reached"));
        assert_eq!(capped.sent(), 0);
        assert_eq!(fake.chat_bodies.lock().unwrap().len(), before);
        assert!(capped.ledger().stopped.is_some());
        let r = capped.ask("S", "P", None, 30).await;
        assert!(matches!(r, Err(CallErr::Cap(_))));
        drop(tok);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn ask_is_one_completion_with_usage() {
        let fake = Arc::new(Fake { replies: Mutex::new(vec![(200, json!({ "model": "m/x", "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": "{\"say\":\"hi\"}" } }], "usage": { "prompt_tokens": 50, "completion_tokens": 5 } }))]), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let run = run_on(&base, None);
        let (t, m, u) = run.ask("SYS", "USER", Some(500), 30).await.unwrap();
        assert_eq!((t.as_str(), m.as_str(), u.input, u.output), ("{\"say\":\"hi\"}", "m/x", 50, 5));
        // No cost in the reply: priced from the model's rates and counted as estimated.
        let led = run.ledger();
        assert!((led.total.cost_usd - (50.0 * 2e-6 + 5.0 * 1e-5)).abs() < 1e-12);
        assert_eq!(led.cost_estimated_calls, 1);
        let b = &fake.chat_bodies.lock().unwrap()[0];
        // An Anthropic model: the system prompt is one text part carrying
        // the cache breakpoint (batchend cache fix), the same text.
        assert_eq!(b["messages"][0]["content"][0]["text"], "SYS");
        assert_eq!(b["messages"][1]["content"], "USER");
        assert_eq!(b["max_tokens"], 500);
        assert!(b.get("tools").is_none());
    }

    /// batchend cache fix, with the 14:01 Opus run's real usage: every one
    /// of its 22 one-step calls wrote its whole prompt to the cache and none
    /// read any (ledger 1797541222-replykit.json: 265712 prompt tokens, 0
    /// cached, 265624 cache-write), because each step is a new two-message
    /// request whose breakpoint (top-level hint = end of the user prompt)
    /// never repeats. Now: the breakpoint sits on the system prompt, which
    /// repeats byte for byte from step to step; the user prompt carries none;
    /// no top-level hint on a one-shot. The tool loop (a growing
    /// conversation) keeps the top-level hint. Other models: no hint at all.
    #[tokio::test]
    async fn one_shot_cache_breakpoint_is_on_the_repeating_system_prompt() {
        let led: Value = serde_json::from_str(r#"{"total":{"calls":22,"prompt_tokens":265712,"cached_tokens":0,"cache_write_tokens":265624}}"#).unwrap();
        assert_eq!(led["total"]["cached_tokens"], 0, "the recorded run read nothing from the cache");
        let reply = |n: usize| (200, json!({ "model": DEFAULT_MODEL, "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": format!("{{\"say\":\"s{n}\",\"run\":\"ls\",\"done\":false}}") } }], "usage": { "prompt_tokens": 100, "completion_tokens": 10, "cost": 0.00001 } }));
        let fake = Arc::new(Fake { replies: Mutex::new((0..3).map(reply).collect()), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let run = run_on(&base, None);
        run.ask("SYSTEM PROMPT", "GOAL\nSTEP 1", None, 30).await.unwrap();
        run.ask("SYSTEM PROMPT", "GOAL\nSTEP 1\nSTEP 2", None, 30).await.unwrap();
        let bodies = fake.chat_bodies.lock().unwrap().clone();
        for b in &bodies {
            assert!(b.get("cache_control").is_none(), "no top-level hint on a one-shot: it wrote the changing user prompt every call");
            let sys = &b["messages"][0];
            assert_eq!(sys["role"], "system");
            assert_eq!(sys["content"].as_array().unwrap().len(), 1);
            assert_eq!(sys["content"][0]["type"], "text");
            assert_eq!(sys["content"][0]["cache_control"]["type"], "ephemeral");
            assert!(b["messages"][1]["content"].is_string(), "the user prompt carries no breakpoint");
        }
        assert_eq!(bodies[0]["messages"][0], bodies[1]["messages"][0], "the cached prefix repeats byte for byte");
        assert_ne!(bodies[0]["messages"][1], bodies[1]["messages"][1]);
        // A non-Anthropic model: plain strings, no hint anywhere (unchanged).
        let mut ds = run_on(&base, None);
        ds.cfg.model = "deepseek/deepseek-v4.1-flash-1214".into();
        let b = ds.ask_body("S", "U", 100);
        assert_eq!(b["messages"][0]["content"], "S");
        assert!(b.get("cache_control").is_none() && !b.to_string().contains("cache_control"));
        // The tool loop's body keeps the top-level (moving) hint.
        let t = run.body(&[json!({ "role": "system", "content": "S" })], Some(&json!([])), 100, Some("sb-x"));
        assert_eq!(t["cache_control"]["type"], "ephemeral");
        assert_eq!(t["messages"][0]["content"], "S");
    }

    /// The reply DeepSeek V4.1 Flash really sent in a backend smoke
    /// (work/hfix/smoke-miner-log.txt): tool-call markup as text, no tool_calls.
    const SMOKE_DSML: &str = "<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"run\" string=\"true\">cd /cartridge && ls -la && ls docs playbooks src/replykit";

    fn markup_reply(text: &str) -> (u16, Value) {
        (200, json!({ "model": DEFAULT_MODEL, "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": text } }], "usage": { "prompt_tokens": 1000, "completion_tokens": 30, "cost": 0.00004 } }))
    }

    fn final_reply() -> (u16, Value) {
        (200, json!({ "model": DEFAULT_MODEL, "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": "{\"say\":\"done\",\"done\":true}" } }], "usage": { "prompt_tokens": 1000, "completion_tokens": 10, "cost": 0.00004 } }))
    }

    /// Runs one tools session against the local OpenRouter stand-in and the
    /// real box MCP handler. Returns the end, the box tool calls made, the
    /// request bodies and the stream's text lines.
    async fn markup_session(tag: &str, replies: Vec<(u16, Value)>) -> (SessionEnd, usize, Vec<Value>, Vec<String>) {
        let fake = Arc::new(Fake { replies: Mutex::new(replies), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let d = std::env::temp_dir().join(format!("dos-or-markup-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let wm = crate::workspace::WorkspaceManager::new(&d).unwrap();
        let sb = super::super::SandboxManager::new(&wm, Arc::new(|_| {}));
        let tok = super::super::boxtool::open(super::super::boxtool::BoxCtx { sandbox: sb, box_id: "no-such-box".into(), slug: "x".into(), out_skills: d.clone(), max_calls: 20 });
        let run = run_on(&base, None);
        let stop = AtomicBool::new(false);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let end = run.run_session("SYS", &tok.url(&base), 20, "GOAL", 60, &stop, &tx).await;
        let calls = tok.calls();
        drop(tx);
        drop(tok);
        let mut text = vec![];
        while let Some(e) = rx.recv().await {
            if let StreamEvent::Text(t) = e {
                text.push(t);
            }
        }
        let bodies = fake.chat_bodies.lock().unwrap().clone();
        assert_eq!(run.ledger().total.calls as usize, bodies.len(), "every completion is in the ledger");
        let _ = std::fs::remove_dir_all(&d);
        (end, calls, bodies, text)
    }

    #[test]
    fn text_tool_markup_is_detected_generically() {
        for (s, m) in [
            (SMOKE_DSML, "|dsml|"),
            ("<｜DSML｜function_calls>\n<｜DSML｜invoke name=\"box_exec\">", "|dsml|"),
            ("<｜tool▁calls▁begin｜><｜tool▁call▁begin｜>function<｜tool▁sep｜>box_exec", "<|tool_call"),
            ("<tool_call>\n{\"name\": \"box_exec\", \"arguments\": {\"command\": \"ls\"}}\n</tool_call>", "<tool_call"),
            ("I'll look.\n<function_calls>\n<invoke name=\"box_exec\">", "<function_call"),
            ("<invoke name=\"box_exec\"><parameter name=\"command\">ls</parameter></invoke>", "<invokename="),
            ("<function=box_exec>{\"command\":\"ls\"}</function>", "<function="),
            ("[TOOL_CALLS] [{\"name\": \"box_exec\"}]", "[tool_calls]"),
            ("<|python_tag|>box_exec.call(command=\"ls\")", "<|python_tag|>"),
        ] {
            assert_eq!(text_tool_markup(s), Some(m), "{s}");
        }
        for s in [
            "",
            "{\"say\":\"2 veins, 2 skills\",\"done\":true}",
            "Reading the help. Next I will invoke the CLI with --help and call verify_check.",
            "cat a | grep b | wc -l; echo '<b>bold</b>' ; x <= 3 || y",
            "the function returns a tool; calls = 3",
        ] {
            assert_eq!(text_tool_markup(s), None, "{s}");
        }
        assert!(markup_nudge("|dsml|").contains("real tool call via the tools API"));
    }

    /// DSML in the text mid-session: one nudge (a user turn naming the
    /// problem), the model then makes a real call and finishes. The markup is
    /// never run: only the two real box_exec calls reach the box server.
    #[tokio::test]
    async fn markup_reply_gets_one_nudge_and_the_session_recovers() {
        let (end, calls, bodies, text) = markup_session("ok", vec![tool_reply("replykit --help", 0.001), markup_reply(SMOKE_DSML), tool_reply("ls /cartridge", 0.001), final_reply()]).await;
        assert_eq!((end.subtype.as_str(), end.is_error, end.turns), ("success", false, 4), "{end:?}");
        assert_eq!(end.text, "{\"say\":\"done\",\"done\":true}");
        assert_eq!(calls, 2, "only the real tool calls ran; the markup was not parsed into one");
        assert_eq!(bodies.len(), 4);
        let msgs = bodies[2]["messages"].as_array().unwrap();
        let n = msgs.len();
        assert_eq!(msgs[n - 2]["role"], "assistant", "the markup reply is echoed as it was");
        assert!(msgs[n - 2].get("tool_calls").is_none());
        assert_eq!(msgs[n - 1]["role"], "user");
        assert!(msgs[n - 1]["content"].as_str().unwrap().contains("real tool call via the tools API"), "{}", msgs[n - 1]);
        assert_eq!(bodies[2]["tool_choice"], "auto", "the request is otherwise unchanged");
        let nudges: Vec<&String> = text.iter().filter(|t| t.starts_with("[tool loop]")).collect();
        assert_eq!(nudges.len(), 1, "{text:?}");
        assert!(nudges[0].contains("Corrective nudge 1/3") && nudges[0].contains("|dsml|"), "{}", nudges[0]);
        // Only one nudge was ever sent.
        let nudge_turns = bodies.last().unwrap()["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.contains("tool-call markup"))).count();
        assert_eq!(nudge_turns, 1);
    }

    /// The model repeats the markup right after the nudge: the session fails
    /// loud (an error, never a 0-skill "success"), with a clear reason that
    /// classifies as neither a usage wall nor a rate limit.
    #[tokio::test]
    async fn markup_again_after_the_nudge_fails_loud() {
        let (end, calls, bodies, text) = markup_session("fail", vec![markup_reply(SMOKE_DSML), markup_reply("<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"run\">ls")]).await;
        assert_eq!((end.subtype.as_str(), end.is_error, end.turns), ("error_during_execution", true, 2), "{end:?}");
        assert!(end.text.starts_with("OpenRouter model_tool_protocol: "), "{}", end.text);
        assert!(end.text.contains("again right after a corrective nudge") && end.text.contains(DEFAULT_MODEL), "{}", end.text);
        assert_eq!(classify(&end.text), ErrClass::Other, "not a wall, not transient: the batch fails, it is not parked or retried");
        assert_eq!((calls, bodies.len()), (0, 2), "nothing ran and nothing more was sent");
        assert!(text.last().unwrap().starts_with("[tool loop] OpenRouter model_tool_protocol"), "{text:?}");
        // Markup that keeps coming back between real calls: a nudge each
        // time, and the 4th occurrence fails loud.
        let mut r = vec![];
        for i in 0..3 {
            r.push(markup_reply(SMOKE_DSML));
            r.push(tool_reply(&format!("echo {i}"), 0.001));
        }
        r.push(markup_reply(SMOKE_DSML));
        r.push(final_reply());
        let (end, calls, bodies, _) = markup_session("cap", r).await;
        assert_eq!((end.subtype.as_str(), end.is_error, end.turns), ("error_during_execution", true, 7), "{end:?}");
        assert!(end.text.contains("4 times in this session (3 corrective nudges already sent)"), "{}", end.text);
        // The test box token closes after its 2nd "box stopped answering", so
        // count the tool results the loop sent back: one per real call (3),
        // none for the 4 markup replies; and 3 nudges.
        let last = bodies.last().unwrap()["messages"].as_array().unwrap().clone();
        let tool_results = last.iter().filter(|m| m["role"] == "tool").count();
        let nudge_turns = last.iter().filter(|m| m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.contains("tool-call markup"))).count();
        assert_eq!((tool_results, nudge_turns, bodies.len()), (3, 3, 7));
        assert!((1..=3).contains(&calls), "{calls}");
        // A reply with real tool calls is never second-guessed, markup or not.
        let mut both = tool_reply("ls", 0.001);
        both.1["choices"][0]["message"]["content"] = json!("<tool_call>ignored text</tool_call>");
        let (end, calls, _, text) = markup_session("both", vec![both, final_reply()]).await;
        assert_eq!((end.subtype.as_str(), calls), ("success", 1));
        assert!(!text.iter().any(|t| t.starts_with("[tool loop]")));
    }

    /// The empty reply DeepSeek really sent in the dsml smoke (pass 0, wet
    /// batch 2): finish_reason stop, 289 output tokens, no text, no tool calls.
    fn empty_reply() -> (u16, Value) {
        (200, json!({ "model": DEFAULT_MODEL, "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": "", "reasoning": "Let me think about the flags." } }], "usage": { "prompt_tokens": 1000, "completion_tokens": 289, "cost": 0.00004 } }))
    }

    fn step_text(text: &str) -> (u16, Value) {
        (200, json!({ "model": DEFAULT_MODEL, "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": text } }], "usage": { "prompt_tokens": 1000, "completion_tokens": 20, "cost": 0.00004 } }))
    }

    #[test]
    fn empty_reply_is_classified_generically() {
        let (c, _) = parse_completion(&empty_reply().1).unwrap();
        assert!(is_empty_reply(&c));
        let (c, _) = parse_completion(&json!({ "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": null } }] })).unwrap();
        assert!(is_empty_reply(&c), "null content is empty");
        let (c, _) = parse_completion(&json!({ "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": "  \n " } }] })).unwrap();
        assert!(is_empty_reply(&c), "whitespace is empty");
        // Not empty: text, a real tool call, or a max_tokens cut (keeps its own error).
        let (c, _) = parse_completion(&step_text("{\"say\":\"x\"}").1).unwrap();
        assert!(!is_empty_reply(&c));
        let (c, _) = parse_completion(&deepseek_tool_reply("ls").1).unwrap();
        assert!(!is_empty_reply(&c), "content null but a tool call");
        let (c, _) = parse_completion(&json!({ "choices": [{ "finish_reason": "length", "message": { "role": "assistant", "content": "" } }] })).unwrap();
        assert!(!is_empty_reply(&c), "a max_tokens cut is not retried");
        let e = empty_reply_error(DEFAULT_MODEL, "stop");
        assert!(e.starts_with("OpenRouter model_empty_reply: ") && e.contains(DEFAULT_MODEL) && e.contains("finish_reason stop"), "{e}");
        assert_eq!(classify(&e), ErrClass::Other, "fails the batch; never parked as a wall or waited out as transient");
    }

    /// One-step path (`ask`, what coop::step_routed_with and the dry
    /// one-shots call): an empty reply is sent again with the byte-identical
    /// request, and the second reply is used. Counted in the ledger.
    #[tokio::test]
    async fn step_empty_reply_retried_once_then_succeeds() {
        let fake = Arc::new(Fake { replies: Mutex::new(vec![empty_reply(), step_text("{\"say\":\"ok\",\"run\":\"replykit --help\"}")]), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let run = run_on(&base, None);
        run.set_vein("flags:replykit/optimization-study");
        let (t, _, _) = run.ask("SYS", "USER", Some(500), 30).await.unwrap();
        assert_eq!(t, "{\"say\":\"ok\",\"run\":\"replykit --help\"}");
        let bodies = fake.chat_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2, "exactly one retry");
        assert_eq!(bodies[0], bodies[1], "the same request, no prompt change");
        let led = run.ledger();
        assert_eq!((led.total.calls, led.empty_replies, led.empty_retries, led.empty_failures), (2, 1, 1, 0));
        assert_eq!(led.empty_events, vec![EmptyEvent { at: led.empty_events[0].at, vein: "flags:replykit/optimization-study".into(), path: "step".into(), finish: "stop".into(), output_tokens: 289, action: "retry".into() }]);
        assert_eq!(led.per_vein["flags:replykit/optimization-study"].calls, 2, "the retry is billed to the same vein");
    }

    /// Two empty replies in a row: fail loud as model_empty_reply (never an
    /// empty "finished" step), nothing more is sent, both are in the ledger.
    #[tokio::test]
    async fn step_empty_reply_twice_fails_loud() {
        let fake = Arc::new(Fake { replies: Mutex::new(vec![empty_reply(), empty_reply(), step_text("{\"say\":\"never sent\"}")]), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let run = run_on(&base, None);
        let e = run.ask("SYS", "USER", Some(500), 30).await.unwrap_err();
        assert!(matches!(e, CallErr::Other(_)), "{e:?}");
        assert!(e.text().starts_with("OpenRouter model_empty_reply: ") && e.text().contains("finish_reason stop"), "{}", e.text());
        assert_eq!(classify(&e.text()), ErrClass::Other);
        let bodies = fake.chat_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2, "one retry, then nothing more is sent");
        assert_eq!(bodies[0], bodies[1]);
        let led = run.ledger();
        assert_eq!((led.total.calls, led.empty_replies, led.empty_retries, led.empty_failures), (2, 2, 1, 1));
        assert_eq!(led.empty_events.iter().map(|e| e.action.as_str()).collect::<Vec<_>>(), vec!["retry", "fail"]);
        // A max_tokens cut is not retried: one call, its own error.
        let fake = Arc::new(Fake { replies: Mutex::new(vec![(200, json!({ "model": DEFAULT_MODEL, "choices": [{ "finish_reason": "length", "message": { "role": "assistant", "content": "" } }], "usage": { "prompt_tokens": 10, "completion_tokens": 500 } }))]), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let run = run_on(&base, None);
        let e = run.ask("SYS", "USER", Some(500), 30).await.unwrap_err();
        assert!(e.text().contains("an empty reply (finish_reason length)"), "{}", e.text());
        assert_eq!((fake.chat_bodies.lock().unwrap().len(), run.ledger().empty_replies), (1, 0));
    }

    /// Tool loop: an empty reply mid-session used to end it as "success"
    /// with no text. Now the same request goes again (the empty reply is not
    /// added to the conversation) and the session carries on.
    #[tokio::test]
    async fn tools_empty_reply_retried_once_then_succeeds() {
        let (end, calls, bodies, text) = markup_session("empty-ok", vec![tool_reply("replykit --help", 0.001), empty_reply(), tool_reply("ls /cartridge", 0.001), final_reply()]).await;
        assert_eq!((end.subtype.as_str(), end.is_error), ("success", false), "{end:?}");
        assert_eq!(end.text, "{\"say\":\"done\",\"done\":true}");
        assert_eq!((calls, bodies.len()), (2, 4));
        assert_eq!(bodies[1], bodies[2], "the retry is the same request, no prompt change");
        let last = bodies.last().unwrap()["messages"].as_array().unwrap();
        assert!(!last.iter().any(|m| m["role"] == "assistant" && m["content"] == "" && m.get("tool_calls").is_none()), "the empty reply never entered the conversation");
        let lines: Vec<&String> = text.iter().filter(|t| t.starts_with("[tool loop]")).collect();
        assert_eq!(lines.len(), 1, "{text:?}");
        assert!(lines[0].contains("empty reply") && lines[0].contains("retrying the same request (1/1)"), "{}", lines[0]);
    }

    /// Tool loop: two empty replies in a row fail loud as model_empty_reply
    /// (error_during_execution, never "success" with nothing in it). Empty
    /// replies that are not in a row each get their own retry.
    #[tokio::test]
    async fn tools_empty_reply_twice_fails_loud() {
        let (end, calls, bodies, text) = markup_session("empty-fail", vec![empty_reply(), empty_reply(), final_reply()]).await;
        assert_eq!((end.subtype.as_str(), end.is_error), ("error_during_execution", true), "{end:?}");
        assert!(end.text.starts_with("OpenRouter model_empty_reply: ") && end.text.contains(DEFAULT_MODEL), "{}", end.text);
        assert_eq!(classify(&end.text), ErrClass::Other);
        assert_eq!((calls, bodies.len()), (0, 2), "nothing ran and nothing more was sent");
        assert_eq!(bodies[0], bodies[1]);
        assert!(text.last().unwrap().starts_with("[tool loop] OpenRouter model_empty_reply"), "{text:?}");
        // Not in a row: empty, real call, empty, final -> both retried, success.
        let (end, calls, bodies, _) = markup_session("empty-apart", vec![empty_reply(), tool_reply("ls", 0.001), empty_reply(), final_reply()]).await;
        assert_eq!((end.subtype.as_str(), calls, bodies.len()), ("success", 1, 4), "{end:?}");
    }

    /// DeepSeek's reply shape on OpenRouter: no text, `reasoning` plus
    /// `reasoning_details`, a tool call with no id and fenced arguments.
    fn deepseek_tool_reply(cmd: &str) -> (u16, Value) {
        (200, json!({ "model": DEFAULT_MODEL, "choices": [{ "finish_reason": "tool_calls", "native_finish_reason": "tool_calls", "message": { "role": "assistant", "content": null, "refusal": null, "reasoning": "The goal asks for the GPU; check it first.", "reasoning_details": [{ "type": "reasoning.text", "text": "The goal asks for the GPU; check it first.", "format": "unknown", "index": 0 }], "tool_calls": [{ "index": 0, "type": "function", "function": { "name": "box_exec", "arguments": format!("```json\n{}\n```", json!({ "command": cmd })) } }] } }], "usage": { "prompt_tokens": 900, "completion_tokens": 40, "prompt_tokens_details": { "cached_tokens": 0 }, "completion_tokens_details": { "reasoning_tokens": 25 }, "cost": 0.00005 } }))
    }

    fn deepseek_final(text: &str) -> (u16, Value) {
        (200, json!({ "model": DEFAULT_MODEL, "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": text, "reasoning": "Done; reply with the JSON.", "reasoning_details": [{ "type": "reasoning.text", "text": "Done; reply with the JSON.", "index": 0 }] } }], "usage": { "prompt_tokens": 1000, "completion_tokens": 20, "cost": 0.00004 } }))
    }

    #[test]
    fn walls_on_an_openrouter_run_are_worded_as_openrouter() {
        let cases = [
            ("rea: REPLAY stops at pass 2: Claude usage limit", "rea: REPLAY stops at pass 2: OpenRouter usage limit"),
            ("rea: P2 ran out of Claude usage (v2 parked it; dry ran on the cheap tier).", "rea: P2 ran out of OpenRouter usage (v2 parked it; dry ran on the cheap tier)."),
            ("rea: P2's usage limit cut off 2 skill(s) mid-run", "rea: P2's usage limit cut off 2 skill(s) mid-run (OpenRouter backend)"),
            ("rea · P2 error: OpenRouter usage limit reached (HTTP 402)", "rea · P2 error: OpenRouter usage limit reached (HTTP 402)"),
            ("rea: batch 3 wrote 2 skills", "rea: batch 3 wrote 2 skills"),
        ];
        for (a, b) in cases {
            let w = reword_wall(a.to_string());
            assert_eq!(w, b);
        }
    }

    #[test]
    fn the_cartridge_run_config_names_the_model_unless_the_run_does() {
        let rc: super::super::runconfig::RunConfig = toml::from_str("openrouter_model = \"z-ai/glm-5.3\"").unwrap();
        let unnamed = OrCfg::from_args(Some("openrouter"), None, None, None).unwrap().unwrap();
        assert_eq!(with_cartridge_model(unnamed.clone(), &rc).model, "z-ai/glm-5.3");
        assert_eq!(with_cartridge_model(unnamed, &Default::default()).model, DEFAULT_MODEL);
        let named = OrCfg::from_args(Some("openrouter"), Some("anthropic/claude-opus-5.5".into()), None, None).unwrap().unwrap();
        assert_eq!(with_cartridge_model(named.clone(), &rc).model, "anthropic/claude-opus-5.5");
        assert!(serde_json::to_string(&named).unwrap().contains("model_given"));
        assert!(!serde_json::to_string(&OrCfg::from_args(Some("openrouter"), None, None, None).unwrap().unwrap()).unwrap().contains("model_given"));
        // A cartridge's run config (data) parses with its model.
        let h: super::super::runconfig::RunConfig = toml::from_str("net_allow = [\"hf.co\"]\nopenrouter_model = \"deepseek/deepseek-v4.1-flash-1214\"").unwrap();
        assert_eq!(h.openrouter_model.as_deref(), Some(DEFAULT_MODEL));
    }

    #[test]
    fn the_cap_reads_unrounded() {
        assert_eq!(usd(0.000424), "$0.000424");
        assert_eq!(usd(0.05), "$0.05");
        assert_eq!(usd(5.0), "$5");
        let r = run_on("http://127.0.0.1:1", Some(0.000424));
        let e = r.cap_check(&json!({ "messages": ["x".repeat(4000)] }), 1000).unwrap_err().text();
        assert!(e.contains("of the $0.000424 cap"), "{e}");
    }

    #[test]
    fn deepseek_tool_calls_and_reasoning_are_normalized_and_echoed() {
        let (c, _) = parse_completion(&deepseek_tool_reply("ls /").1).unwrap();
        assert_eq!(c.tool_calls.len(), 1);
        assert_eq!(c.tool_calls[0]["id"], "sb_call_0", "a missing id gets one (the tool result must name it)");
        assert_eq!(c.tool_calls[0]["function"]["arguments"], "{\"command\":\"ls /\"}", "the ```json fence is stripped");
        assert_eq!(c.message["role"], "assistant");
        assert_eq!(c.message["content"], "");
        assert_eq!(c.message["reasoning_details"][0]["type"], "reasoning.text", "reasoning goes back as returned");
        assert!(c.message["reasoning"].as_str().unwrap().contains("GPU"));
        assert!(c.message.get("refusal").is_none(), "provider-only fields are dropped");
        assert_eq!(c.reasoning_tokens, 25);
        // Repeated ids and object arguments (other open models) are fixed too.
        let calls = normalize_tool_calls(Some(&json!([
            { "id": "x", "function": { "name": "box_exec", "arguments": { "command": "a" } } },
            { "id": "x", "function": { "name": "verify_check", "arguments": "" } },
            { "id": "y", "function": { "name": "" } }
        ])));
        assert_eq!(calls.len(), 2, "a call with no name is not a call");
        assert_eq!((calls[0]["id"].as_str(), calls[1]["id"].as_str()), (Some("x"), Some("sb_call_1")));
        assert_eq!(calls[0]["function"]["arguments"], "{\"command\":\"a\"}");
        assert_eq!(calls[1]["function"]["arguments"], "");
        assert_eq!(DEFAULT_MODEL, "deepseek/deepseek-v4.1-flash-1214");
    }

    /// Fake RunPod for the merged test: a pod that answers the GPU lane's
    /// scripts and records each command it was asked to run.
    struct FakePod {
        cmds: Mutex<Vec<String>>,
        out_tgz: Vec<u8>,
        terminated: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl super::super::gpupod::PodApi for FakePod {
        async fn price(&self, _gpu: &str, _cloud: &str) -> std::result::Result<Option<f64>, super::super::gpupod::ApiErr> {
            Ok(Some(0.17))
        }
        async fn create(&self, body: &Value) -> std::result::Result<super::super::gpupod::PodInfo, super::super::gpupod::ApiErr> {
            Ok(super::super::gpupod::PodInfo { id: "podX".into(), name: body["name"].as_str().unwrap_or("").into(), status: "PROVISIONING".into(), cost: Some(0.17) })
        }
        async fn get(&self, id: &str) -> std::result::Result<super::super::gpupod::PodInfo, super::super::gpupod::ApiErr> {
            Ok(super::super::gpupod::PodInfo { id: id.into(), name: String::new(), status: "RUNNING".into(), cost: None })
        }
        async fn exec(&self, _id: &str, argv: &[String], env: &BTreeMap<String, String>, _t: u32) -> std::result::Result<super::super::gpupod::ExecOut, super::super::gpupod::ApiErr> {
            use base64::Engine as _;
            let s = argv.last().cloned().unwrap_or_default();
            let out = if s.contains("sb-ready") {
                "sb-ready".to_string()
            } else if s.contains("setsid") {
                self.cmds.lock().unwrap().push(env.get("SB_CMD").cloned().unwrap_or_default());
                "started".into()
            } else if s.contains(".rc ]") {
                "rc=0".into()
            } else if s.starts_with("tail -c") {
                "NVIDIA RTX A4000 (on the pod)".into()
            } else if s.contains("stat -c %s") {
                self.out_tgz.len().to_string()
            } else if s.starts_with("dd if=") {
                if s.contains("skip=0 ") { base64::engine::general_purpose::STANDARD.encode(&self.out_tgz) } else { String::new() }
            } else {
                String::new()
            };
            Ok(super::super::gpupod::ExecOut { stdout: out, stderr: String::new(), code: Some(0), timed_out: false })
        }
        async fn terminate(&self, id: &str) -> std::result::Result<(), super::super::gpupod::ApiErr> {
            self.terminated.lock().unwrap().push(id.into());
            Ok(())
        }
        async fn list(&self) -> std::result::Result<Vec<super::super::gpupod::PodInfo>, super::super::gpupod::ApiErr> {
            Ok(vec![])
        }
    }

    /// Both features together: a run on the OpenRouter backend (DeepSeek's
    /// reply shape) against a box whose recipe has `[sandbox.gpu]`. The tool
    /// loop's box_exec goes through the real box server and
    /// `SandboxManager::exec` to the GPU pod (not podman), the pod's /out comes
    /// back to the host, and the box passes the miner's tools check.
    #[tokio::test]
    async fn openrouter_loop_runs_its_commands_on_the_gpu_pod() {
        let d = tempfile::tempdir().unwrap();
        let stage = d.path().join("stage");
        std::fs::create_dir_all(stage.join("skills")).unwrap();
        std::fs::write(stage.join("pod-proof.txt"), "written on the pod").unwrap();
        let tgz = std::process::Command::new("tar").arg("-C").arg(&stage).args(["-czf", "-", "."]).output().unwrap().stdout;
        let pod = Arc::new(FakePod { cmds: Mutex::new(vec![]), out_tgz: tgz, terminated: Mutex::new(vec![]) });
        let gspec: super::super::gpupod::GpuSpec = toml::from_str("types = [\"NVIDIA RTX A4000\"]\nimage = \"img:1\"\nmax_minutes = 20\nspend_cap_usd = 2.0\nready_minutes = 1").unwrap();
        let lease = super::super::gpupod::launch(pod.clone(), &gspec, "gpubox", Duration::from_millis(1), &|_s: String| {}).await.unwrap();
        let spec = super::super::SandboxSpec { gpu: Some(gspec), network: super::super::Network::Open, ..Default::default() };
        assert!(spec.validate().is_ok());
        let wm = crate::workspace::WorkspaceManager::new(d.path().join("ws")).unwrap();
        let sb = super::super::SandboxManager::new(&wm, Arc::new(|_| {}));
        let workdir = sb.test_pod_box("gpubox", "cart", spec, lease.clone()).await;
        // The miner's tools check (`tools_ready`): a container, isolated.
        let s = sb.get("gpubox").await.unwrap();
        assert!(s.runtime == super::super::RuntimeKind::Podman && s.isolated && s.spec.gpu.is_some());

        let fake = Arc::new(Fake { replies: Mutex::new(vec![deepseek_tool_reply("nvidia-smi --query-gpu=name --format=csv,noheader"), deepseek_final("{\"say\":\"1 vein, 0 skills\",\"done\":true}")]), chat_bodies: Mutex::new(vec![]) });
        let base = serve(fake.clone()).await;
        let tok = super::super::boxtool::open(super::super::boxtool::BoxCtx { sandbox: sb.clone(), box_id: "gpubox".into(), slug: "cart".into(), out_skills: workdir.join("out").join("skills"), max_calls: 5 });
        let mut run = run_on(&base, None);
        run.cfg.model = DEFAULT_MODEL.into();
        let stop = AtomicBool::new(false);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let end = run.run_session("SYS", &tok.url(&base), 10, "GOAL", 60, &stop, &tx).await;
        assert_eq!((end.subtype.as_str(), end.is_error, end.turns), ("success", false, 2), "{end:?}");
        assert_eq!(end.text, "{\"say\":\"1 vein, 0 skills\",\"done\":true}");
        assert_eq!(tok.calls(), 1);
        // The command ran on the pod, as the box server wrapped it.
        let cmds = pod.cmds.lock().unwrap().clone();
        assert!(cmds.iter().any(|c| c.contains("nvidia-smi --query-gpu=name")), "{cmds:?}");
        // The pod's answer went back to the model, with the reasoning echoed
        // and the tool result naming the normalized call id.
        let bodies = fake.chat_bodies.lock().unwrap().clone();
        assert_eq!(bodies[0]["model"], DEFAULT_MODEL);
        assert!(bodies[0].get("cache_control").is_none(), "the Anthropic cache hint is for Anthropic models only");
        let msgs = bodies[1]["messages"].as_array().unwrap();
        assert_eq!(msgs[2]["reasoning_details"][0]["type"], "reasoning.text");
        assert_eq!(msgs[2]["tool_calls"][0]["id"], "sb_call_0");
        assert_eq!(msgs[3]["tool_call_id"], "sb_call_0");
        assert!(msgs[3]["content"].as_str().unwrap().contains("NVIDIA RTX A4000 (on the pod)"), "{}", msgs[3]["content"]);
        // /out came back from the pod to the host.
        assert_eq!(std::fs::read_to_string(workdir.join("out").join("pod-proof.txt")).unwrap(), "written on the pod");
        let led = run.ledger();
        assert_eq!(led.total.calls, 2);
        assert!((led.total.cost_usd - 0.00009).abs() < 1e-12);
        drop(tok);
        lease.terminate().await.unwrap();
        assert_eq!(pod.terminated.lock().unwrap().as_slice(), ["podX"]);
    }

    #[test]
    fn base_url_and_key_rules() {
        assert!(model_id_ok("anthropic/claude-sonnet-5.5") && model_id_ok("~anthropic/claude-opus-latest") && !model_id_ok("x") && !model_id_ok("a/b c"));
        let r = run_on("http://127.0.0.1:1", None);
        assert!(!format!("{r:?}").contains("test-key"), "the key is never in Debug output");
    }
}
