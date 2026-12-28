//! SKILL GATEWAY: a cartridge's proven skills, served to outside agents over
//! MCP (JSON-RPC 2.0, streamable HTTP with plain JSON answers, or stdio).
//!
//! * Only cartridges switched ON are served
//!   (`.skill-library/gateway.json`: `{"enabled":{"rea":true}}`; all off by default).
//! * TOOLS: the cartridge's skills SkillBridge proved (`pass`) that have a
//!   `scripts/run.sh` and a `skillbridge-run` usage line. Each `<arg>` in the
//!   usage line is a string input (`[arg]` optional); `files` carries input
//!   files ({name: base64}) into the box.
//! * A call boots a FRESH box of the cartridge (gear from the play cache,
//!   like the Miner), stages that one skill at `$OUT_DIR/skills/<name>/`,
//!   runs its run.sh from `/cartridge`, returns its output and the files it
//!   wrote under `$OUT_DIR`, and ejects without saving. A failed call never
//!   changes the skill's status; every call is logged
//!   (`.skill-library/gateway-log.jsonl`, last 1000).
//! * PROMPTS: the other proven skills (pass without a run.sh, and shipped);
//!   `prompts/get` hands over the SKILL.md body.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::miner::{self, MinedSkill};
use super::{RuntimeKind, SandboxManager, SessionStatus};
use crate::workspace::WorkspaceManager;

/// The MCP revision we speak (older ones a client asks for are accepted).
pub const PROTOCOL: &str = "2025-06-18";
pub(crate) const PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const STATE_FILE: &str = "gateway.json";
const LOG_FILE: &str = "gateway-log.jsonl";
const LOG_KEEP: usize = 1000;
/// Most gateway boxes running at once (calls on one cartridge also take turns).
pub const MAX_BOXES: usize = 2;
/// run.sh gets this long (`timeout 600`), plus a little for the box.
const RUN_SECS: u64 = 600;
/// How long a call waits for its turn before giving up.
const QUEUE_SECS: u64 = 300;
/// Text returned inline from output files, in total.
const INLINE_CAP: usize = 64 * 1024;
/// Where uploaded input files land inside the box.
pub const IN_DIR: &str = "/cartridge/.dos/in";
const SKILLS: &str = "skills";

// ------------------------------------------------------------------ state

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GatewayState {
    #[serde(default)]
    pub enabled: BTreeMap<String, bool>,
}

fn lib(root: &Path) -> PathBuf {
    root.join(miner::real_lib())
}

pub fn load_state(root: &Path) -> GatewayState {
    std::fs::read_to_string(lib(root).join(STATE_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn is_enabled(root: &Path, slug: &str) -> bool {
    load_state(root).enabled.get(slug).copied().unwrap_or(false)
}

pub fn set_enabled(root: &Path, slug: &str, on: bool) -> std::io::Result<GatewayState> {
    let mut s = load_state(root);
    if on {
        s.enabled.insert(slug.to_string(), true);
    } else {
        s.enabled.remove(slug);
    }
    std::fs::create_dir_all(lib(root))?;
    std::fs::write(lib(root).join(STATE_FILE), serde_json::to_string_pretty(&s).unwrap_or_default())?;
    Ok(s)
}

// ------------------------------------------------------------------ usage lines

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct UsageArg {
    /// Input name (a-z0-9_), or the word itself for a literal.
    pub name: String,
    /// As the usage line writes it (`<image.iso>`, `[max-records]`).
    pub label: String,
    pub required: bool,
    /// Takes several words (`[column ...]`): split on spaces, or an array.
    pub variadic: bool,
    /// A bare word of the usage line, passed as is (not an input).
    pub literal: bool,
}

/// An input name from usage text: lowercase a-z0-9 and `_`.
fn ident(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') && !out.is_empty() {
            out.push('_');
        }
    }
    let mut out = out.trim_matches('_').to_string();
    out.truncate(48);
    let out = out.trim_end_matches('_').to_string();
    if out.is_empty() {
        "arg".into()
    } else if out.starts_with(|c: char| c.is_ascii_digit()) {
        format!("a_{out}")
    } else {
        out
    }
}

/// Split a usage tail into groups: `<..>`, `[..]` (nesting allowed) and bare words.
fn groups(s: &str) -> Vec<String> {
    let mut v = vec![];
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i].is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        if cs[i] == '#' {
            break;
        }
        if cs[i] == '(' {
            // A note in parentheses ("(no inputs)"): not an input.
            let mut d = 0i32;
            while i < cs.len() {
                match cs[i] {
                    '(' => d += 1,
                    ')' => d -= 1,
                    _ => {}
                }
                i += 1;
                if d <= 0 {
                    break;
                }
            }
            continue;
        }
        if cs[i] == '<' || cs[i] == '[' {
            let (mut sq, mut ang) = (0i32, 0i32);
            while i < cs.len() {
                match cs[i] {
                    '[' => sq += 1,
                    ']' => sq -= 1,
                    '<' => ang += 1,
                    '>' => ang -= 1,
                    _ => {}
                }
                i += 1;
                if sq <= 0 && ang <= 0 {
                    break;
                }
            }
        } else {
            while i < cs.len() && !cs[i].is_whitespace() {
                i += 1;
            }
        }
        v.push(cs[start..i].iter().collect());
    }
    v
}

/// The inputs of a `skillbridge-run` usage line
/// (`scripts/run.sh <binary> <arch> [max-entries] [column ...]`).
pub fn parse_usage(usage: &str) -> Vec<UsageArg> {
    let words: Vec<&str> = usage.split_whitespace().collect();
    let Some(at) = words.iter().position(|w| w.ends_with("run.sh")) else { return vec![] };
    // The tail after the script, from the original text (keeps spacing inside groups).
    let mut rest = usage;
    for w in &words[..=at] {
        if let Some(i) = rest.find(w) {
            rest = &rest[i + w.len()..];
        }
    }
    let mut out: Vec<UsageArg> = vec![];
    for g in groups(rest) {
        let t = g.trim();
        if t == "..." || t == "…" {
            if let Some(last) = out.iter_mut().rev().find(|a| !a.literal) {
                last.variadic = true;
            }
            continue;
        }
        let a = if let Some(inner) = t.strip_prefix('<').and_then(|x| x.strip_suffix('>')) {
            let variadic = inner.ends_with("...");
            UsageArg { name: ident(inner.trim_end_matches('.')), label: t.into(), required: true, variadic, literal: false }
        } else if let Some(inner) = t.strip_prefix('[').map(|x| x.strip_suffix(']').unwrap_or(x)) {
            // (An unclosed `[...` is a usage line clipped at 160 chars.)
            let inner = inner.trim();
            let words: Vec<&str> = inner.split_whitespace().collect();
            let dots = inner.contains("...") || inner.contains('…');
            let variadic = dots || words.len() > 1;
            let name = if words.len() == 1 && !dots {
                ident(inner.trim_start_matches('-'))
            } else if inner.starts_with('-') {
                ident(words[0].trim_start_matches('-'))
            } else {
                let head = inner.split("...").next().unwrap_or(inner).split('…').next().unwrap_or(inner);
                ident(&head.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
            };
            UsageArg { name, label: t.into(), required: false, variadic, literal: false }
        } else if t.starts_with('<') {
            UsageArg { name: ident(t.trim_start_matches('<')), label: t.into(), required: false, variadic: true, literal: false }
        } else if t.chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '-') && t.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:=/".contains(c)) {
            UsageArg { name: t.into(), label: t.into(), required: false, variadic: false, literal: true }
        } else {
            // Prose, not a word of the command line.
            continue;
        };
        out.push(a);
    }
    // Unique names ("files" is taken by the upload input).
    let mut seen: HashSet<String> = HashSet::from(["files".to_string()]);
    for a in out.iter_mut().filter(|a| !a.literal) {
        let base = a.name.clone();
        let mut n = 2;
        while seen.contains(&a.name) {
            a.name = format!("{base}_{n}");
            n += 1;
        }
        seen.insert(a.name.clone());
    }
    out
}

// ------------------------------------------------------------------ tools + prompts

/// An MCP tool name for a skill: `-` and anything outside [A-Za-z0-9_] become
/// `_`, 64 chars at most, unique among `taken`.
/// The Gateway's built-in search tool (never a skill's tool name).
pub const SEARCH_TOOL: &str = "search_skills";

pub fn tool_name(skill: &str, taken: &mut HashSet<String>) -> String {
    let mut base: String = skill.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    if base.is_empty() {
        base = "skill".into();
    }
    base.truncate(64);
    let mut name = base.clone();
    let mut n = 2;
    while taken.contains(&name) {
        let suf = format!("_{n}");
        let mut b = base.clone();
        b.truncate(64 - suf.len());
        name = format!("{b}{suf}");
        n += 1;
    }
    taken.insert(name.clone());
    name
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Tool {
    pub name: String,
    pub skill: String,
    /// wet | dry
    pub kind: String,
    pub description: String,
    pub use_when: String,
    /// The `skillbridge-run` usage line.
    pub usage: String,
    pub args: Vec<UsageArg>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PromptInfo {
    pub name: String,
    pub skill: String,
    pub kind: String,
    /// pass | shipped
    pub status: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct HeldBack {
    pub needs: usize,
    pub reference: usize,
    pub fail: usize,
    pub untested: usize,
}

fn skills_dir(root: &Path) -> PathBuf {
    lib(root).join(SKILLS)
}

/// Tool-worthy: proven by SkillBridge, with a run.sh and its usage line.
fn is_tool(k: &MinedSkill, skills: &Path) -> bool {
    k.status == "pass" && k.run.contains("run.sh") && skills.join(&k.name).join("scripts").join("run.sh").is_file()
}

pub fn select_tools(all: &[MinedSkill], slug: &str, skills: &Path) -> Vec<Tool> {
    let mut taken: HashSet<String> = [SEARCH_TOOL.to_string()].into_iter().collect();
    let mut ks: Vec<&MinedSkill> = all.iter().filter(|k| k.slug == slug && is_tool(k, skills)).collect();
    ks.sort_by(|a, b| a.name.cmp(&b.name));
    ks.into_iter()
        .map(|k| Tool {
            name: tool_name(&k.name, &mut taken),
            skill: k.name.clone(),
            kind: if k.kind == "dry" { "dry".into() } else { "wet".into() },
            description: k.description.clone(),
            use_when: k.use_when.clone(),
            usage: k.run.clone(),
            args: parse_usage(&k.run),
        })
        .collect()
}

pub fn select_prompts(all: &[MinedSkill], slug: &str, skills: &Path) -> Vec<PromptInfo> {
    let mut v: Vec<PromptInfo> = all
        .iter()
        .filter(|k| k.slug == slug && (k.status == "shipped" || (k.status == "pass" && !is_tool(k, skills))))
        // A shipped skill is never verified, so the injection scan guards it here.
        .filter(|k| k.status != "shipped" || super::safety::injection_scan(&std::fs::read_to_string(skills.join(&k.name).join("SKILL.md")).unwrap_or_default()).is_empty())
        .map(|k| PromptInfo { name: k.name.clone(), skill: k.name.clone(), kind: if k.kind == "dry" { "dry".into() } else { "wet".into() }, status: k.status.clone(), description: k.description.clone() })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

pub fn held_back(all: &[MinedSkill], slug: &str) -> HeldBack {
    let mut h = HeldBack::default();
    for k in all.iter().filter(|k| k.slug == slug) {
        match k.status.as_str() {
            "needs" => h.needs += 1,
            "reference" => h.reference += 1,
            "fail" => h.fail += 1,
            "untested" => h.untested += 1,
            _ => {}
        }
    }
    h
}

/// Marks the skills the Gateway serves now: its cartridge is on, and the
/// skill is one of its tools or prompts. Read only.
pub fn mark_served(root: &Path, all: &mut [MinedSkill]) {
    let state = load_state(root);
    let dir = skills_dir(root);
    let mut served: HashSet<(String, String)> = HashSet::new();
    for (slug, on) in &state.enabled {
        if !*on {
            continue;
        }
        for t in select_tools(all, slug, &dir) {
            served.insert((slug.clone(), t.skill));
        }
        for p in select_prompts(all, slug, &dir) {
            served.insert((slug.clone(), p.skill));
        }
    }
    for k in all.iter_mut() {
        k.served = served.contains(&(k.slug.clone(), k.name.clone()));
    }
}

pub fn tools(root: &Path, slug: &str) -> Vec<Tool> {
    select_tools(&miner::library(root), slug, &skills_dir(root))
}

pub fn prompts(root: &Path, slug: &str) -> Vec<PromptInfo> {
    select_prompts(&miner::library(root), slug, &skills_dir(root))
}

/// What a tool tells the agent, inputs and files included.
pub fn tool_description(t: &Tool, slug: &str) -> String {
    let mut d = t.description.trim().to_string();
    if !t.use_when.is_empty() && !d.contains(t.use_when.trim()) {
        d.push_str(&format!(" {}", t.use_when.trim()));
    }
    d.push_str(&format!(
        "\n\nRuns `{}` in a fresh {slug} box (proven by SkillBridge). To pass an input file, put it in `files` as {{\"name.ext\": \"<base64>\"}}: it is written to {IN_DIR}/name.ext, and any argument whose value is exactly that file name is replaced by its in-box path. Files the run writes under $OUT_DIR come back in the result.",
        t.usage
    ));
    d
}

pub fn input_schema(t: &Tool) -> Value {
    let mut props = serde_json::Map::new();
    let mut req = vec![];
    for a in t.args.iter().filter(|a| !a.literal) {
        let mut desc = format!("{} in `{}`", a.label, t.usage);
        if a.variadic {
            desc.push_str(". Several values: separate them with spaces");
        }
        if !a.required {
            desc.push_str(". Optional");
        }
        props.insert(a.name.clone(), json!({ "type": "string", "description": desc }));
        if a.required {
            req.push(Value::String(a.name.clone()));
        }
    }
    props.insert(
        "files".into(),
        json!({ "type": "object", "description": format!("Optional input files: {{file name: base64 content}}. Written to {IN_DIR}/<name>; an argument equal to a file name resolves to that path."), "additionalProperties": { "type": "string" } }),
    );
    json!({ "type": "object", "properties": props, "required": req })
}

// ------------------------------------------------------------------ arguments

/// One shell word, single-quoted.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn val_words(v: &Value, variadic: bool) -> Vec<String> {
    match v {
        Value::Null => vec![],
        Value::String(s) if variadic => s.split_whitespace().map(String::from).collect(),
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().flat_map(|x| val_words(x, false)).collect(),
        Value::Bool(b) => vec![b.to_string()],
        Value::Number(n) => vec![n.to_string()],
        o => vec![o.to_string()],
    }
}

/// A safe file name for an upload (no folders, no dotfiles).
pub fn upload_name(n: &str) -> Option<String> {
    let base = n.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let clean: String = base.chars().filter(|c| !c.is_control() && *c != '\0').collect();
    (!clean.is_empty() && !clean.starts_with('.') && clean.len() <= 200).then_some(clean)
}

/// The command-line words for a call, in usage order. Missing required
/// inputs are an error; a skipped optional before a given one is passed as
/// an empty word. `files` maps upload names to their in-box paths.
pub fn build_argv(t: &Tool, args: &Value, files: &HashMap<String, String>) -> Result<Vec<String>, String> {
    let get = |n: &str| args.get(n).filter(|v| !v.is_null() && v.as_str() != Some(""));
    let missing: Vec<&str> = t.args.iter().filter(|a| a.required && !a.literal && get(&a.name).is_none()).map(|a| a.name.as_str()).collect();
    if !missing.is_empty() {
        return Err(format!("missing input{}: {}", if missing.len() == 1 { "" } else { "s" }, missing.join(", ")));
    }
    let last = t.args.iter().rposition(|a| a.literal || get(&a.name).is_some());
    let mut out = vec![];
    let Some(last) = last else { return Ok(out) };
    for a in &t.args[..=last] {
        if a.literal {
            out.push(a.name.clone());
            continue;
        }
        match get(&a.name) {
            None => {
                if !a.variadic {
                    out.push(String::new());
                }
            }
            Some(v) => {
                for w in val_words(v, a.variadic) {
                    out.push(files.get(&w).cloned().unwrap_or(w));
                }
            }
        }
    }
    Ok(out)
}

fn decode_b64(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    let s = if s.starts_with("data:") { s.split_once(',').map(|x| x.1).unwrap_or(s) } else { s };
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let e = base64::engine::general_purpose::STANDARD;
    e.decode(&s).ok().or_else(|| base64::engine::general_purpose::URL_SAFE.decode(&s).ok()).or_else(|| base64::engine::general_purpose::STANDARD_NO_PAD.decode(s.trim_end_matches('=')).ok())
}

// ------------------------------------------------------------------ call log

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LogEntry {
    pub ts: u64,
    pub slug: String,
    pub tool: String,
    #[serde(default)]
    pub client: String,
    #[serde(default)]
    pub ms: u64,
    pub ok: bool,
    #[serde(default)]
    pub exit: Option<i32>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default, rename = "box")]
    pub box_id: String,
    #[serde(default)]
    pub note: String,
}

static LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn append_log(root: &Path, e: &LogEntry) {
    let _g = LOG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let p = lib(root).join(LOG_FILE);
    let _ = std::fs::create_dir_all(lib(root));
    let mut text = std::fs::read_to_string(&p).unwrap_or_default();
    text.push_str(&serde_json::to_string(e).unwrap_or_default());
    text.push('\n');
    let n = text.lines().filter(|l| !l.trim().is_empty()).count();
    if n > LOG_KEEP {
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).skip(n - LOG_KEEP).collect();
        text = lines.join("\n") + "\n";
    }
    let _ = std::fs::write(&p, text);
}

/// Newest first.
pub fn read_log(root: &Path, limit: usize) -> Vec<LogEntry> {
    let t = std::fs::read_to_string(lib(root).join(LOG_FILE)).unwrap_or_default();
    let mut v: Vec<LogEntry> = t.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    v.reverse();
    v.truncate(limit.max(1));
    v
}

/// Day number in Arizona time (UTC-7 all year).
fn az_day(ms: u64) -> i64 {
    ((ms / 1000) as i64 - 7 * 3600).div_euclid(86_400)
}

// ------------------------------------------------------------------ running

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ActiveCall {
    pub slug: String,
    pub tool: String,
    pub client: String,
    pub started_ms: u64,
    /// queued | booting | running
    pub phase: String,
    #[serde(rename = "box")]
    pub box_id: String,
}

struct Gate {
    boxes: tokio::sync::Semaphore,
    per_slug: tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    active: std::sync::Mutex<Vec<(u64, ActiveCall)>>,
    sessions: std::sync::Mutex<HashMap<String, String>>,
    seq: std::sync::atomic::AtomicU64,
}

static GATE: LazyLock<Gate> = LazyLock::new(|| Gate {
    boxes: tokio::sync::Semaphore::new(MAX_BOXES),
    per_slug: Default::default(),
    active: Default::default(),
    sessions: Default::default(),
    seq: Default::default(),
});

fn set_active(key: u64, f: impl FnOnce(&mut ActiveCall)) {
    if let Some((_, a)) = GATE.active.lock().unwrap_or_else(|p| p.into_inner()).iter_mut().find(|(k, _)| *k == key) {
        f(a);
    }
}

pub fn active() -> Vec<ActiveCall> {
    GATE.active.lock().unwrap_or_else(|p| p.into_inner()).iter().map(|(_, a)| a.clone()).collect()
}

/// A new MCP session id, remembering the client's name for the call log.
pub fn new_session(client: &str) -> String {
    let n = GATE.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id = format!("dos-{:x}-{n:x}", crate::cartridge::now_ms());
    let mut m = GATE.sessions.lock().unwrap_or_else(|p| p.into_inner());
    if m.len() > 500 {
        m.clear();
    }
    m.insert(id.clone(), client.to_string());
    id
}

pub fn session_client(id: &str) -> Option<String> {
    GATE.sessions.lock().unwrap_or_else(|p| p.into_inner()).get(id).cloned()
}

#[derive(Debug, Clone, PartialEq)]
pub struct CallOutcome {
    pub text: String,
    pub is_error: bool,
    pub exit: Option<i32>,
    pub files: Vec<String>,
    pub box_id: String,
}

fn fail(text: impl Into<String>) -> CallOutcome {
    CallOutcome { text: text.into(), is_error: true, exit: None, files: vec![], box_id: String::new() }
}

/// Run one tool in a fresh box of its cartridge and eject it (no save).
pub async fn run_tool(sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, slug: &str, t: &Tool, args: &Value, client: &str) -> CallOutcome {
    // Inputs first, so a bad call never boots a box.
    let uploads: Vec<(String, Vec<u8>)> = match args.get("files") {
        None | Some(Value::Null) => vec![],
        Some(Value::Object(m)) => {
            let mut v = vec![];
            for (k, val) in m {
                let Some(name) = upload_name(k) else { return fail(format!("bad file name `{k}` in files")) };
                let Some(bytes) = val.as_str().and_then(decode_b64) else { return fail(format!("files.{k} isn't base64 text")) };
                v.push((name, bytes));
            }
            v
        }
        Some(_) => return fail("`files` must be an object: {file name: base64 content}"),
    };
    let names: HashMap<String, String> = uploads.iter().map(|(n, _)| (n.clone(), format!("{IN_DIR}/{n}"))).collect();
    if let Err(e) = build_argv(t, args, &names) {
        return fail(format!("{e}. Usage: {}", t.usage));
    }
    let st = miner::MINER.status().await;
    if st.running && (st.current.as_deref() == Some(slug) || st.queue.iter().any(|q| q == slug)) {
        return fail(format!("The Skill Miner is working on {slug} right now, so the gateway won't open a second box of it. Try again when the Miner is done."));
    }
    let key = GATE.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    GATE.active.lock().unwrap_or_else(|p| p.into_inner()).push((
        key,
        ActiveCall { slug: slug.into(), tool: t.name.clone(), client: client.into(), started_ms: crate::cartridge::now_ms(), phase: "queued".into(), box_id: String::new() },
    ));
    let out = run_queued(sandbox, manager, slug, t, args, &uploads, key).await;
    GATE.active.lock().unwrap_or_else(|p| p.into_inner()).retain(|(k, _)| *k != key);
    out
}

async fn run_queued(sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, slug: &str, t: &Tool, args: &Value, uploads: &[(String, Vec<u8>)], key: u64) -> CallOutcome {
    // One box per cartridge at a time (its play cache moves into the box),
    // MAX_BOXES in all.
    let lock = GATE.per_slug.lock().await.entry(slug.to_string()).or_default().clone();
    let wait = Duration::from_secs(QUEUE_SECS);
    let Ok(_mine) = tokio::time::timeout(wait, lock.lock()).await else {
        return fail(format!("another gateway call on {slug} is still running; waited {QUEUE_SECS} s for its turn"));
    };
    let Ok(Ok(_permit)) = tokio::time::timeout(wait, GATE.boxes.acquire()).await else {
        return fail(format!("{MAX_BOXES} gateway boxes are already running; waited {QUEUE_SECS} s for one to free up"));
    };
    set_active(key, |a| a.phase = "booting".into());
    // A gateway box has no timer: it's ejected below when the run ends, and
    // if this call never gets there (a panic), dropping the lease lets the
    // reaper eject it within seconds.
    let lease = super::BoxLease::new();
    let s = match sandbox.start_job(manager, slug, super::BoxOwner::Gateway, &lease).await {
        Ok(s) => s,
        Err(e) => return fail(format!("the {slug} box didn't start: {e}")),
    };
    let id = s.id.clone();
    set_active(key, |a| {
        a.phase = "running".into();
        a.box_id = id.clone();
    });
    let res = run_in_box(sandbox, manager.root(), &id, t, args, uploads).await;
    let _ = sandbox.eject(&id, false, "gateway").await;
    drop(lease);
    let mut r = res;
    r.box_id = id;
    r
}

async fn run_in_box(sandbox: &Arc<SandboxManager>, root: &Path, id: &str, t: &Tool, args: &Value, uploads: &[(String, Vec<u8>)]) -> CallOutcome {
    let Ok((cart, session)) = sandbox.coop_context(id).await else { return fail("the box went away") };
    if session.status != SessionStatus::Running {
        return fail("the box isn't running");
    }
    let Some(out) = sandbox.out_dir(id).await else { return fail("the box has no /out") };
    let staged = out.join(SKILLS).join(&t.skill);
    if let Err(e) = crate::workspace::copy_dir(&skills_dir(root).join(&t.skill), &staged, &[]) {
        return fail(format!("couldn't stage the skill: {e}"));
    }
    let in_dir = cart.join(".dos").join("in");
    let box_in = if session.runtime == RuntimeKind::Podman { IN_DIR.to_string() } else { in_dir.display().to_string() };
    let mut paths = HashMap::new();
    for (n, bytes) in uploads {
        if std::fs::create_dir_all(&in_dir).and_then(|_| std::fs::write(in_dir.join(n), bytes)).is_err() {
            return fail(format!("couldn't write {n} into the box"));
        }
        paths.insert(n.clone(), format!("{box_in}/{n}"));
    }
    let argv = match build_argv(t, args, &paths) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let quoted: Vec<String> = argv.iter().map(|a| sh_quote(a.as_str())).collect();
    let cmd = format!("cd /cartridge 2>/dev/null; timeout {RUN_SECS} bash \"${{OUT_DIR:-/out}}/skills/{}/scripts/run.sh\" {} 2>&1", t.skill, quoted.join(" "));
    let started = Instant::now();
    let r = sandbox.exec_for(id, &cmd, RUN_SECS + 30).await;
    let secs = started.elapsed().as_secs();
    let (code, output, timed_out) = match r {
        Ok(r) => (r.code, r.output, r.timed_out || r.code == Some(124)),
        Err(e) => return fail(format!("the box stopped answering: {e}")),
    };
    let (files, listing) = collect_out(&out);
    let ok = code == Some(0) && !timed_out;
    let mut text = format!(
        "$ scripts/run.sh {}\n[{} · box {id} · {secs}s · {}{}]\n\n{}",
        quoted.join(" "),
        t.skill,
        if timed_out { "timed out".to_string() } else { format!("exit {}", code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())) },
        if session.play.setup_status == "failed" { " · the box's install step failed" } else { "" },
        output.trim_end()
    );
    if !listing.is_empty() {
        text.push_str("\n\n");
        text.push_str(&listing);
    }
    CallOutcome { text, is_error: !ok, exit: code, files, box_id: String::new() }
}

/// Files the run wrote under $OUT_DIR (the staged skill aside): a listing
/// with small text files inline, up to INLINE_CAP in all.
fn collect_out(out: &Path) -> (Vec<String>, String) {
    let mut all = vec![];
    super::walk(out, out, &mut all);
    let skills = format!("{SKILLS}/");
    let mut files: Vec<super::OutFile> = all.into_iter().filter(|f| !f.path.starts_with(&skills)).collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    if files.is_empty() {
        return (vec![], String::new());
    }
    let mut budget = INLINE_CAP;
    let mut head = format!("--- files written to $OUT_DIR ({}) ---\n", files.len());
    let mut body = String::new();
    for f in &files {
        let mut inline = false;
        if (f.bytes as usize) <= budget {
            if let Ok(b) = std::fs::read(out.join(&f.path)) {
                if let (Ok(s), false) = (std::str::from_utf8(&b), b.contains(&0)) {
                    budget -= b.len();
                    body.push_str(&format!("\n=== {} ===\n{}\n", f.path, s.trim_end()));
                    inline = true;
                }
            }
        }
        head.push_str(&format!("{} ({} bytes{})\n", f.path, f.bytes, if inline { "" } else { ", not inlined" }));
    }
    (files.into_iter().map(|f| f.path).collect(), head + &body)
}

/// Run a call and append it to the call log.
async fn call_logged(sandbox: Option<&Arc<SandboxManager>>, manager: &WorkspaceManager, slug: &str, t: &Tool, args: &Value, client: &str) -> CallOutcome {
    let started = Instant::now();
    let o = match sandbox {
        Some(sb) => run_tool(sb, manager, slug, t, args, client).await,
        None => fail("no sandbox in this process"),
    };
    append_log(
        manager.root(),
        &LogEntry {
            ts: crate::cartridge::now_ms(),
            slug: slug.into(),
            tool: t.name.clone(),
            client: client.into(),
            ms: started.elapsed().as_millis() as u64,
            ok: !o.is_error,
            exit: o.exit,
            files: o.files.iter().take(50).cloned().collect(),
            box_id: o.box_id.clone(),
            note: if o.is_error && o.exit.is_none() { o.text.chars().take(200).collect() } else { String::new() },
        },
    );
    o
}

// ------------------------------------------------------------------ JSON-RPC

fn rpc_ok(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_err(id: &Value, code: i64, msg: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg.into() } })
}

/// The client name an `initialize` carries.
pub fn init_client(msg: &Value) -> Option<String> {
    if msg.get("method")?.as_str()? != "initialize" {
        return None;
    }
    msg.pointer("/params/clientInfo/name").and_then(Value::as_str).map(String::from)
}

/// Answer one JSON-RPC message for cartridge `slug`. None for a
/// notification (no id). `sandbox` is None in tests (tools/call then errors).
pub async fn handle(sandbox: Option<&Arc<SandboxManager>>, manager: &WorkspaceManager, slug: &str, client: &str, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let Some(id) = id.filter(|v| !v.is_null()) else {
        // Notifications (initialized, cancelled...) and stray responses.
        return None;
    };
    if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_empty() {
        return Some(rpc_err(&id, -32600, "not a JSON-RPC 2.0 request"));
    }
    let root = manager.root();
    if !is_enabled(root, slug) {
        return Some(rpc_err(&id, -32001, format!("cartridge `{slug}` isn't served: switch it on in SkillBridge > Gateway")));
    }
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let all = miner::library(root);
    let sk = skills_dir(root);
    match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL);
            let v = if PROTOCOLS.contains(&asked) { asked } else { PROTOCOL };
            let n = select_tools(&all, slug, &sk).len();
            Some(rpc_ok(
                &id,
                json!({
                    "protocolVersion": v,
                    "capabilities": { "tools": { "listChanged": false }, "prompts": { "listChanged": false } },
                    "serverInfo": { "name": format!("skillbridge-{slug}"), "title": format!("SkillBridge · {slug}"), "version": env!("CARGO_PKG_VERSION") },
                    "instructions": format!("{n} proven {slug} skills as tools. Each call runs the skill's run.sh in a fresh, throwaway {slug} box and returns its output and the files it wrote. Pass input files in `files` (base64). Prompts hold the other proven skills as instructions."),
                }),
            ))
        }
        "ping" => Some(rpc_ok(&id, json!({}))),
        "tools/list" => {
            let ts = select_tools(&all, slug, &sk);
            append_log(root, &LogEntry { ts: crate::cartridge::now_ms(), slug: slug.into(), tool: "tools/list".into(), client: client.into(), ms: 0, ok: true, exit: None, files: vec![], box_id: String::new(), note: format!("{} tools", ts.len()) });
            let idx = super::skillindex::load(root);
            let mut list: Vec<Value> = ts
                .iter()
                .map(|t| {
                    let row = idx.skills.get(&t.skill);
                    json!({ "name": t.name, "title": t.skill, "description": tool_description(t, slug), "inputSchema": input_schema(t), "_meta": { "category": row.map(|r| r.cat.category.clone()).unwrap_or_default(), "rank": row.map(|r| r.rank) } })
                })
                .collect();
            // Search over every proven skill of this cartridge (tools and
            // prompts), ranked; quarantined/unproven skills never show.
            list.push(json!({ "name": SEARCH_TOOL, "title": "search skills", "description": format!("Search the proven {slug} skills by what the user asks, in their own words: rare words count most, word variants match, each skill's asks (intents.md or its Prompts), name, description, category and tags are read; a tool answers the asks of the prompt skills it carries out and a prompt skill those of its tools. Best match first, then rank. Returns skill, kind, category, tags, rank, description and, when an ask matched, intent (that ask), intent_score, intent_via (the prompt or tool skill it came from), wet (the tools a prompt skill runs), score (0-100, how well it answers the whole ask) and asks_stale (true when its asks changed since its proof; informational), so you can pick a tool or prompt."), "inputSchema": { "type": "object", "properties": { "query": { "type": "string", "description": "the user's ask or words to match; empty lists the best-ranked" }, "limit": { "type": "integer", "description": "most results (default 20)" } } } }));
            Some(rpc_ok(&id, json!({ "tools": list })))
        }
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if name == SEARCH_TOOL {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20).clamp(1, 200) as usize;
                let hits = super::skillindex::search(root, Some(slug), q, limit);
                return Some(rpc_ok(&id, json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&hits).unwrap_or_default() }], "isError": false })));
            }
            let ts = select_tools(&all, slug, &sk);
            let Some(t) = ts.iter().find(|t| t.name == name) else {
                return Some(rpc_err(&id, -32602, format!("unknown tool `{name}` for {slug}")));
            };
            // Its own task: a client that hangs up mid-call still gets its
            // box ejected and the call logged.
            let (sb, m, sl, t2, c2) = (sandbox.cloned(), manager.clone(), slug.to_string(), t.clone(), client.to_string());
            // Agent event feed: the call as one step; the box's own commands
            // inside it are marked actor gateway too.
            use crate::agent_events::{scope_ctx, Actor, AgentEvent, Ctx, Kind};
            let ev = |k| AgentEvent::new(k).actor(Actor::Gateway).cartridge(slug).skill(&t.skill).cmd(&format!("tool {} · {client}", t.name));
            ev(Kind::StepStart).emit();
            let ctx = Ctx { actor: Actor::Gateway, via: None };
            let o = tokio::spawn(scope_ctx(ctx, async move { call_logged(sb.as_ref(), &m, &sl, &t2, &args, &c2).await })).await.unwrap_or_else(|e| fail(format!("the call crashed: {e}")));
            let mut end = ev(Kind::StepEnd).exit(o.exit).ok(!o.is_error);
            end.box_id = Some(o.box_id.clone()).filter(|b| !b.is_empty());
            end.emit();
            Some(rpc_ok(&id, json!({ "content": [{ "type": "text", "text": o.text }], "isError": o.is_error })))
        }
        "prompts/list" => {
            let list: Vec<Value> = select_prompts(&all, slug, &sk).iter().map(|p| json!({ "name": p.name, "title": p.skill, "description": p.description })).collect();
            Some(rpc_ok(&id, json!({ "prompts": list })))
        }
        "prompts/get" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let ps = select_prompts(&all, slug, &sk);
            let Some(p) = ps.iter().find(|p| p.name == name) else {
                return Some(rpc_err(&id, -32602, format!("unknown prompt `{name}` for {slug}")));
            };
            let md = std::fs::read_to_string(sk.join(&p.skill).join("SKILL.md")).unwrap_or_default();
            let body = miner::parse_front(&md).body;
            Some(rpc_ok(
                &id,
                json!({ "description": p.description, "messages": [{ "role": "user", "content": { "type": "text", "text": format!("Use the `{}` skill ({slug}): {}\n\n{}", p.skill, p.description, body.trim()) } }] }),
            ))
        }
        _ => Some(rpc_err(&id, -32601, format!("method `{method}` not supported"))),
    }
}

// ------------------------------------------------------------------ console

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CartStatus {
    pub slug: String,
    pub name: String,
    pub enabled: bool,
    pub tools: usize,
    pub wet: usize,
    pub dry: usize,
    pub prompts: usize,
    pub held_back: HeldBack,
    pub calls_today: usize,
    pub ok_today: usize,
    pub failed_today: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct GatewayStatus {
    pub protocol: String,
    pub max_boxes: usize,
    pub cartridges: Vec<CartStatus>,
    pub active: Vec<ActiveCall>,
}

/// Every cartridge with skills (or switched on), with what it would serve.
pub fn status(manager: &WorkspaceManager) -> GatewayStatus {
    let root = manager.root();
    let all = miner::library(root);
    let sk = skills_dir(root);
    let state = load_state(root);
    let names: HashMap<String, String> = manager.list().unwrap_or_default().into_iter().map(|w| (w.slug, w.name)).collect();
    let mut slugs: Vec<String> = all.iter().map(|k| k.slug.clone()).filter(|s| !s.is_empty()).collect();
    slugs.extend(state.enabled.keys().cloned());
    slugs.sort();
    slugs.dedup();
    let today = az_day(crate::cartridge::now_ms());
    let log = read_log(root, LOG_KEEP);
    let mut v: Vec<CartStatus> = slugs
        .into_iter()
        .map(|slug| {
            let ts = select_tools(&all, &slug, &sk);
            let calls: Vec<&LogEntry> = log.iter().filter(|e| e.slug == slug && e.tool != "tools/list" && az_day(e.ts) == today).collect();
            CartStatus {
                name: names.get(&slug).cloned().unwrap_or_else(|| slug.clone()),
                enabled: state.enabled.get(&slug).copied().unwrap_or(false),
                wet: ts.iter().filter(|t| t.kind == "wet").count(),
                dry: ts.iter().filter(|t| t.kind == "dry").count(),
                tools: ts.len(),
                prompts: select_prompts(&all, &slug, &sk).len(),
                held_back: held_back(&all, &slug),
                calls_today: calls.len(),
                ok_today: calls.iter().filter(|e| e.ok).count(),
                failed_today: calls.iter().filter(|e| !e.ok).count(),
                slug,
            }
        })
        .collect();
    v.sort_by(|a, b| b.enabled.cmp(&a.enabled).then(b.tools.cmp(&a.tools)).then(a.slug.cmp(&b.slug)));
    GatewayStatus { protocol: PROTOCOL.into(), max_boxes: MAX_BOXES, cartridges: v, active: active() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::miner::LIBRARY_DIR;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dos-gw-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A library skill: status pass gets SkillBridge's proof; `run` adds run.sh + usage.
    fn skill(root: &Path, name: &str, slug: &str, status: &str, kind: &str, run: Option<&str>) {
        let d = root.join(LIBRARY_DIR).join(SKILLS).join(name);
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        let mut meta = format!("  skillbridge-cartridge: \"{slug}\"\n  skillbridge-kind: \"{kind}\"\n  skillbridge-verified: \"{status}\"\n");
        if status == "pass" {
            meta.push_str("  skillbridge-proof: \"scripts/verify.sh exit 0, run by SkillBridge\"\n");
        }
        if let Some(u) = run {
            meta.push_str(&format!("  skillbridge-run: \"{u}\"\n"));
            std::fs::write(d.join("scripts").join("run.sh"), format!("#!/bin/bash\n# usage: {u}\nrea scan \"$1\"\n")).unwrap();
        }
        let md = format!("---\nname: {name}\ndescription: \"Does {name}. Use when the user asks for {name}.\"\nmetadata:\n{meta}---\n\n# {name}\n\nSteps for {name}.\n");
        std::fs::write(d.join("SKILL.md"), md).unwrap();
    }

    fn lib_fixture(tag: &str) -> PathBuf {
        let root = tmp(tag);
        skill(&root, "scan-a-file", "rea", "pass", "dry", Some("scripts/run.sh <binary> [max-entries]"));
        skill(&root, "elf-notes", "rea", "pass", "wet", Some("scripts/run.sh <absolute-path-to-elf>"));
        skill(&root, "no-runner", "rea", "pass", "dry", None);
        skill(&root, "bug-fix", "rea", "shipped", "wet", None);
        skill(&root, "needs-gpu", "rea", "needs", "wet", Some("scripts/run.sh <x>"));
        skill(&root, "broken", "rea", "fail", "wet", Some("scripts/run.sh <x>"));
        skill(&root, "fresh", "rea", "untested", "dry", None);
        skill(&root, "ref", "rea", "reference", "wet", None);
        skill(&root, "other-cart", "archify", "pass", "dry", Some("scripts/run.sh <diagram>"));
        root
    }

    #[test]
    fn tools_are_pass_skills_with_run_sh_only() {
        let root = lib_fixture("sel");
        let t = tools(&root, "rea");
        let names: Vec<&str> = t.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["elf_notes", "scan_a_file"]);
        assert_eq!(t[1].kind, "dry");
        let p = prompts(&root, "rea");
        let pn: Vec<&str> = p.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(pn, vec!["bug-fix", "no-runner"]);
        let all = miner::library(&root);
        assert_eq!(held_back(&all, "rea"), HeldBack { needs: 1, reference: 1, fail: 1, untested: 1 });
        // A pass skill whose run.sh went missing is not a tool.
        std::fs::remove_file(root.join(LIBRARY_DIR).join(SKILLS).join("elf-notes/scripts/run.sh")).unwrap();
        assert_eq!(tools(&root, "rea").len(), 1);
    }

    #[test]
    fn usage_lines_parse_into_inputs() {
        let a = parse_usage("scripts/run.sh <binary> <arch> [max-entries] [device.svd]");
        let n: Vec<(&str, bool)> = a.iter().map(|a| (a.name.as_str(), a.required)).collect();
        assert_eq!(n, vec![("binary", true), ("arch", true), ("max_entries", false), ("device_svd", false)]);
        let a = parse_usage("scripts/run.sh <script.luac> [occurrence-id ...]");
        assert_eq!(a[1].name, "occurrence_id");
        assert!(a[1].variadic && !a[1].required);
        let a = parse_usage("scripts/run.sh <image> [--detail summary]");
        assert_eq!((a[1].name.as_str(), a[1].variadic), ("detail", true));
        let a = parse_usage("scripts/run.sh <binary> <procedure> <arch> [open options such as --target-format raw-binary --architecture <arch> --entry-point <0xentry>]");
        assert_eq!(a.len(), 4);
        assert_eq!(a[3].name, "open_options_such");
        let a = parse_usage("scripts/run.sh </absolute/path/to/app> <provider|all> [<function_name>]");
        let n: Vec<&str> = a.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(n, vec!["absolute_path_to_app", "provider_all", "function_name"]);
        assert!(parse_usage("scripts/run.sh").is_empty());
        // Duplicate names get a suffix; "files" is reserved.
        let a = parse_usage("scripts/run.sh <file> <file> <files>");
        let n: Vec<&str> = a.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(n, vec!["file", "file_2", "files_2"]);
        let a = parse_usage("scripts/run.sh <in> ...");
        assert!(a[0].variadic);
        let a = parse_usage("scripts/run.sh scan <in>");
        assert!(a[0].literal && a[0].name == "scan");
        // Notes and prose are not inputs; a clipped `[...` is optional.
        assert!(parse_usage("scripts/run.sh (no inputs)").is_empty());
        let a = parse_usage("scripts/run.sh [keyword] (run from the REA repo root)");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].name, "keyword");
        let a = parse_usage("scripts/run.sh <path> <--mnemonic|--operand|--scalar> <value> [options such as --mode regex --limit <N> --...");
        let n: Vec<(&str, bool, bool)> = a.iter().map(|a| (a.name.as_str(), a.required, a.literal)).collect();
        assert_eq!(n, vec![("path", true, false), ("mnemonic_operand_scalar", true, false), ("value", true, false), ("options_such_as", false, false)]);
        assert!(parse_usage("scripts/run.sh <file> # then read out/x").len() == 1);
    }

    #[test]
    fn tool_names_are_sanitized_and_unique() {
        let mut taken = HashSet::new();
        assert_eq!(tool_name("analyze-my-elf", &mut taken), "analyze_my_elf");
        assert_eq!(tool_name("analyze_my_elf", &mut taken), "analyze_my_elf_2");
        assert_eq!(tool_name("a.b c", &mut taken), "a_b_c");
        let long = "x".repeat(80);
        let a = tool_name(&long, &mut taken);
        let b = tool_name(&long, &mut taken);
        assert_eq!(a.len(), 64);
        assert_eq!(b.len(), 64);
        assert_ne!(a, b);
        assert!(b.ends_with("_2"));
    }

    #[test]
    fn args_are_quoted_and_files_resolve() {
        assert_eq!(sh_quote("hello.bin"), "hello.bin");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's; rm -rf /"), "'it'\\''s; rm -rf /'");
        assert_eq!(sh_quote("$(id)"), "'$(id)'");
        let t = Tool { name: "t".into(), skill: "t".into(), kind: "dry".into(), description: String::new(), use_when: String::new(), usage: "scripts/run.sh <binary> [limit] [cols ...]".into(), args: parse_usage("scripts/run.sh <binary> [limit] [cols ...]") };
        let files = HashMap::from([("fw.bin".to_string(), "/cartridge/.dos/in/fw.bin".to_string())]);
        assert_eq!(build_argv(&t, &json!({"binary": "fw.bin"}), &files).unwrap(), vec!["/cartridge/.dos/in/fw.bin"]);
        assert_eq!(build_argv(&t, &json!({"binary": "x", "cols": "a b"}), &files).unwrap(), vec!["x", "", "a", "b"]);
        assert_eq!(build_argv(&t, &json!({"binary": "x", "limit": 5}), &files).unwrap(), vec!["x", "5"]);
        assert!(build_argv(&t, &json!({}), &files).unwrap_err().contains("binary"));
        assert_eq!(upload_name("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(upload_name(".env"), None);
        assert_eq!(decode_b64("aGk=").unwrap(), b"hi");
        assert_eq!(decode_b64("data:application/octet-stream;base64,aGk=").unwrap(), b"hi");
        let s = input_schema(&t);
        assert_eq!(s["required"], json!(["binary"]));
        assert!(s["properties"]["files"].is_object());
        assert!(s["properties"]["limit"].is_object());
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    #[test]
    fn json_rpc_serves_only_switched_on_cartridges() {
        let root = lib_fixture("rpc");
        let m = WorkspaceManager::new(&root).unwrap();
        let rt = rt();
        let call = |msg: Value| rt.block_on(handle(None, &m, "rea", "test-client", &msg));
        // Off by default.
        let r = call(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"claude-code"}}})).unwrap();
        assert_eq!(r["error"]["code"], -32001);
        set_enabled(&root, "rea", true).unwrap();
        assert!(is_enabled(&root, "rea") && !is_enabled(&root, "archify"));
        let r = call(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"claude-code"}}})).unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        assert_eq!(init_client(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"codex"}}})).as_deref(), Some("codex"));
        assert!(call(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).is_none());
        assert_eq!(call(json!({"jsonrpc":"2.0","id":2,"method":"ping"})).unwrap()["result"], json!({}));
        let r = call(json!({"jsonrpc":"2.0","id":3,"method":"tools/list"})).unwrap();
        let tl = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tl.len(), 3);
        assert_eq!(tl[1]["name"], "scan_a_file");
        assert_eq!(tl[2]["name"], SEARCH_TOOL, "the built-in search comes last");
        let r = call(json!({"jsonrpc":"2.0","id":31,"method":"tools/call","params":{"name":SEARCH_TOOL,"arguments":{"query":"scan"}}})).unwrap();
        let hits: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(hits.as_array().unwrap().iter().all(|h| h["skill"] != "broken"), "only proven skills are searched");
        assert!(hits.as_array().unwrap().iter().any(|h| h["skill"] == "scan-a-file"));
        assert_eq!(tl[1]["inputSchema"]["required"], json!(["binary"]));
        assert!(tl[1]["description"].as_str().unwrap().contains("files"));
        let r = call(json!({"jsonrpc":"2.0","id":4,"method":"prompts/list"})).unwrap();
        assert_eq!(r["result"]["prompts"].as_array().unwrap().len(), 2);
        let r = call(json!({"jsonrpc":"2.0","id":5,"method":"prompts/get","params":{"name":"no-runner"}})).unwrap();
        assert!(r["result"]["messages"][0]["content"]["text"].as_str().unwrap().contains("Steps for no-runner"));
        let r = call(json!({"jsonrpc":"2.0","id":6,"method":"prompts/get","params":{"name":"broken"}})).unwrap();
        assert_eq!(r["error"]["code"], -32602);
        let r = call(json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"broken","arguments":{}}})).unwrap();
        assert_eq!(r["error"]["code"], -32602);
        // A bad call never reaches a box, is an error result, and is logged.
        let r = call(json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"scan_a_file","arguments":{}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
        let log = read_log(&root, 10);
        assert_eq!(log[0].tool, "scan_a_file");
        assert!(!log[0].ok);
        assert_eq!(log[0].client, "test-client");
        assert_eq!(call(json!({"jsonrpc":"2.0","id":9,"method":"resources/list"})).unwrap()["error"]["code"], -32601);
        // The skill's status didn't change.
        assert!(miner::library(&root).iter().any(|k| k.name == "scan-a-file" && k.status == "pass"));
        // Console status.
        let st = status(&m);
        let rea = st.cartridges.iter().find(|c| c.slug == "rea").unwrap();
        assert!(rea.enabled);
        assert_eq!((rea.tools, rea.prompts, rea.dry, rea.wet), (2, 2, 1, 1));
        assert_eq!((rea.calls_today, rea.failed_today), (1, 1));
        assert_eq!(st.cartridges[0].slug, "rea");
        set_enabled(&root, "rea", false).unwrap();
        assert_eq!(call(json!({"jsonrpc":"2.0","id":10,"method":"tools/list"})).unwrap()["error"]["code"], -32001);
    }

    #[test]
    fn call_log_keeps_the_last_thousand() {
        let root = tmp("log");
        for i in 0..1005u64 {
            append_log(&root, &LogEntry { ts: i, slug: "rea".into(), tool: "t".into(), client: String::new(), ms: 0, ok: true, exit: Some(0), files: vec![], box_id: String::new(), note: String::new() });
        }
        let all = read_log(&root, 5000);
        assert_eq!(all.len(), 1000);
        assert_eq!(all[0].ts, 1004);
        assert_eq!(all[999].ts, 5);
    }
}
