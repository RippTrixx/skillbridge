//! Miner v2: which model (if any) does each kind of mining task, breakers
//! that tell a usage wall from a brief rate limit, and the call log.
//!
//! Tiers: Code (no model), Cheap (Gemini Flash through the router), Strong
//! (Claude Code on the player's plan). A task starts at its tier and moves
//! up only when its output fails SkillBridge's own checks. Nothing here ever
//! sets a skill's status: SkillBridge's verify run alone does that.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::kernel::providers::{ChatRequest, Message};
use crate::kernel::Kernel;
use crate::Result;

/// Provider id the Cheap tier uses (a router provider).
pub const CHEAP: &str = "gemini";
/// Breaker id for Claude Code (the Strong tier).
pub const STRONG: &str = "claude-code";
/// The breaker the Strong tier uses right now: Claude Code's, or the run's
/// OpenRouter backend's (per run, off by default), so one's wall never parks
/// the other.
pub fn strong_breaker() -> &'static str {
    if super::openrouter::active().is_some() {
        super::openrouter::BREAKER
    } else {
        STRONG
    }
}
/// A usage wall with no reset time in its message is probed again after this.
const WALL_NO_EPOCH_SECS: u64 = 30 * 60;
/// Slack after a reset time before the first call.
const WALL_SLACK_SECS: u64 = 60;
/// A provider that keeps rate-limiting after its backoff cools this long.
const TRANSIENT_COOL_SECS: u64 = 5 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Code,
    Cheap,
    Strong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// A CLI command vein the compiler turns into a skill.
    CompileCmd,
    /// Description and "Use when" text for compiled skills.
    Describe,
    /// A dry one-shot for one batch of wet skills.
    DryDraft,
    /// Closed-list sorting of a prove failure (advisory).
    TriageFail,
    /// A wet P2 step (file and doc veins, compiler failures).
    WetVein,
    /// A verify.sh that failed on an otherwise fine skill.
    RepairVerify,
}

impl TaskKind {
    pub fn tier(self) -> Tier {
        match self {
            TaskKind::CompileCmd => Tier::Code,
            TaskKind::Describe | TaskKind::DryDraft | TaskKind::TriageFail | TaskKind::RepairVerify => Tier::Cheap,
            TaskKind::WetVein => Tier::Strong,
        }
    }

    /// The tier a failed task moves up to (one try per tier).
    pub fn escalates_to(self) -> Option<Tier> {
        match self {
            TaskKind::CompileCmd | TaskKind::DryDraft | TaskKind::RepairVerify => Some(Tier::Strong),
            TaskKind::Describe | TaskKind::TriageFail | TaskKind::WetVein => None,
        }
    }
}

/// What a model error means for the miner.
#[derive(Debug, Clone, PartialEq)]
pub enum ErrClass {
    /// The plan's usage window is spent; the reset time when the message
    /// carries one (`...limit reached|<unix seconds>`).
    Wall(Option<u64>),
    /// A brief rate limit or an overloaded server: wait and try again.
    Transient,
    Other,
}

pub fn classify(e: &str) -> ErrClass {
    let l = e.to_lowercase();
    let wall = ["usage credits", "usage limit", "out of usage", "credit balance", "limit reached", "quota"].iter().any(|k| l.contains(k));
    if wall {
        return ErrClass::Wall(reset_epoch(e));
    }
    if ["rate limit", "rate_limit", " 429", "too many requests", "overloaded", " 529", " 503", "timed out", "took longer than"].iter().any(|k| l.contains(k)) {
        return ErrClass::Transient;
    }
    ErrClass::Other
}

/// The reset time a usage-limit message carries after a `|`
/// (`Claude AI usage limit reached|1797100000`).
pub fn reset_epoch(e: &str) -> Option<u64> {
    for (i, _) in e.match_indices('|') {
        let digits: String = e[i + 1..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if (10..=11).contains(&digits.len()) {
            if let Ok(n) = digits.parse::<u64>() {
                // A plausible unix time in seconds (2020..2096).
                if (1_577_836_800..4_000_000_000).contains(&n) {
                    return Some(n);
                }
            }
        }
    }
    None
}

pub fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ------------------------------------------------------------------ breakers

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Breaker {
    /// Unix seconds until which the provider is not called (0: closed).
    pub until: u64,
    /// Why it is open: "wall" or "transient".
    pub why: String,
}

static ROOT: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
static BREAKERS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Breaker>>> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Where the call log and breakers live: `<workspaces>/.dos/v2/`.
pub fn set_root(root: &std::path::Path) {
    let dir = root.join(".dos").join("v2");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(t) = std::fs::read_to_string(dir.join("breakers.json")) {
        if let Ok(m) = serde_json::from_str::<HashMap<String, Breaker>>(&t) {
            if let Ok(mut b) = BREAKERS.lock() {
                for (k, v) in m {
                    b.entry(k).or_insert(v);
                }
            }
        }
    }
    if let Ok(mut r) = ROOT.lock() {
        *r = Some(dir);
    }
}

fn dir() -> Option<PathBuf> {
    ROOT.lock().ok().and_then(|r| r.clone())
}

fn save_breakers() {
    let Some(d) = dir() else { return };
    let snap = BREAKERS.lock().map(|b| b.clone()).unwrap_or_default();
    let _ = std::fs::write(d.join("breakers.json"), serde_json::to_string_pretty(&snap).unwrap_or_default());
}

/// Until when this provider is cooling, if it is.
pub fn cooling(provider: &str) -> Option<u64> {
    let now = now_s();
    BREAKERS.lock().ok().and_then(|b| b.get(provider).map(|x| x.until)).filter(|u| *u > now)
}

/// Open the breaker for a usage wall: to the reset time (plus slack), or
/// for a probe interval when the message had none. Returns the time.
pub fn trip_wall(provider: &str, epoch: Option<u64>) -> u64 {
    let until = match epoch {
        Some(e) if e > now_s() => e + WALL_SLACK_SECS,
        _ => now_s() + WALL_NO_EPOCH_SECS,
    };
    if let Ok(mut b) = BREAKERS.lock() {
        b.insert(provider.to_string(), Breaker { until, why: "wall".into() });
    }
    save_breakers();
    until
}

/// Open the breaker briefly after a rate limit outlasted its backoff.
pub fn trip_transient(provider: &str) -> u64 {
    let until = now_s() + TRANSIENT_COOL_SECS;
    if let Ok(mut b) = BREAKERS.lock() {
        b.insert(provider.to_string(), Breaker { until, why: "transient".into() });
    }
    save_breakers();
    until
}

/// A call went through: close the breaker.
pub fn close(provider: &str) {
    let had = BREAKERS.lock().ok().map(|mut b| b.remove(provider).is_some()).unwrap_or(false);
    if had {
        save_breakers();
    }
}

/// The error text a parked Strong task carries. It keeps the words the v1
/// checks look for, and the reset time after a `|`. It names whose limit it
/// is: Claude's, or the run's OpenRouter backend's (`provider` = the breaker),
/// so triage (Claude only) can tell an OpenRouter park apart.
pub fn parked_error(provider: &str, until: u64) -> Error {
    if provider == super::openrouter::BREAKER {
        Error::Other(format!("OpenRouter usage limit reached (parked by SkillBridge until reset)|{until}"))
    } else {
        Error::Other(format!("Claude usage limit reached (parked by SkillBridge until reset)|{until}"))
    }
}

// ------------------------------------------------------------------ call log

#[derive(Debug, Clone, Serialize)]
pub struct CallRec {
    pub at: u64,
    pub slug: String,
    pub task: TaskKind,
    pub tier: Tier,
    pub model: String,
    pub in_chars: usize,
    pub out_chars: usize,
    pub ms: u64,
    /// ok | wall | transient | error | parked
    pub outcome: String,
    /// A/B measurement only (lean / tools / measure runs): "step" or
    /// "session". Absent on every other line, so the default log is as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_create_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turns: Option<u64>,
}

impl CallRec {
    /// The measurement fields for one call or session.
    pub fn with_usage(mut self, mode: &str, u: &super::claude_code::Usage, turns: u64) -> Self {
        self.mode = Some(mode.into());
        self.in_tokens = Some(u.input);
        self.cache_read_tokens = Some(u.cache_read);
        self.cache_create_tokens = Some(u.cache_create);
        self.out_tokens = Some(u.output);
        self.turns = Some(turns);
        self
    }
}

/// Append one model call to `<workspaces>/.dos/v2/calls.jsonl`.
pub fn log_call(rec: &CallRec) {
    let Some(d) = dir() else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(d.join("calls.jsonl")) {
        let _ = writeln!(f, "{}", serde_json::to_string(rec).unwrap_or_default());
    }
}

/// Record a call made outside `ask` (the v1 paths), timed from `t0`.
pub fn record(slug: &str, task: TaskKind, tier: Tier, model: &str, in_chars: usize, res: &std::result::Result<usize, String>, t0: Instant) {
    let outcome = match res {
        Ok(_) => "ok".to_string(),
        Err(e) => match classify(e) {
            ErrClass::Wall(_) => "wall".into(),
            ErrClass::Transient => "transient".into(),
            ErrClass::Other => "error".into(),
        },
    };
    log_call(&CallRec {
        at: now_s(),
        slug: slug.to_string(),
        task,
        tier,
        model: model.to_string(),
        in_chars,
        out_chars: *res.as_ref().unwrap_or(&0),
        ms: t0.elapsed().as_millis() as u64,
        outcome,
        mode: None,
        in_tokens: None,
        cache_read_tokens: None,
        cache_create_tokens: None,
        out_tokens: None,
        turns: None,
    });
}

/// `record` with the A/B measurement fields (lean / tools / measure runs only).
#[allow(clippy::too_many_arguments)]
pub fn record_measured(slug: &str, task: TaskKind, tier: Tier, model: &str, in_chars: usize, res: &std::result::Result<usize, String>, t0: Instant, mode: &str, usage: &super::claude_code::Usage, turns: u64) {
    let outcome = match res {
        Ok(_) => "ok".to_string(),
        Err(e) => match classify(e) {
            ErrClass::Wall(_) => "wall".into(),
            ErrClass::Transient => "transient".into(),
            ErrClass::Other => "error".into(),
        },
    };
    let rec = CallRec {
        at: now_s(),
        slug: slug.to_string(),
        task,
        tier,
        model: model.to_string(),
        in_chars,
        out_chars: *res.as_ref().unwrap_or(&0),
        ms: t0.elapsed().as_millis() as u64,
        outcome,
        mode: None,
        in_tokens: None,
        cache_read_tokens: None,
        cache_create_tokens: None,
        out_tokens: None,
        turns: None,
    }
    .with_usage(mode, usage, turns);
    log_call(&rec);
}

// ------------------------------------------------------------------ A/B measurement

/// Set by the miner for a lean / tools / measure run: the mode label the
/// call log gets. None (the default) leaves every call as before.
static MEASURE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
/// Usage of the wet Strong calls made through `ask` while measuring; the
/// miner drains it after each step.
static MEASURED: std::sync::Mutex<Vec<super::claude_code::Usage>> = std::sync::Mutex::new(Vec::new());

pub fn set_measure(mode: Option<&str>) {
    if let Ok(mut m) = MEASURE.lock() {
        *m = mode.map(String::from);
    }
    if let Ok(mut m) = MEASURED.lock() {
        m.clear();
    }
}

pub fn measure_mode() -> Option<String> {
    MEASURE.lock().ok().and_then(|m| m.clone())
}

/// Usage recorded by `ask` since the last call (wet Strong calls only).
pub fn take_measured() -> super::claude_code::Usage {
    let mut u = super::claude_code::Usage::default();
    if let Ok(mut m) = MEASURED.lock() {
        for x in m.drain(..) {
            u.add(&x);
        }
    }
    u
}

// ------------------------------------------------------------------ routing

#[derive(Debug, Clone)]
pub struct Reply {
    pub text: String,
    pub model: String,
    pub tier: Tier,
}

/// May the Strong tier spill over to the Anthropic API while Claude Code
/// is cooling? Off unless `SKILLBRIDGE_API_OVERFLOW=1`.
pub fn overflow_on() -> bool {
    std::env::var("SKILLBRIDGE_API_OVERFLOW").map(|v| v.trim() == "1").unwrap_or(false)
}

/// Is the Cheap tier usable right now?
pub async fn cheap_ready(kernel: &Arc<Kernel>) -> bool {
    cooling(CHEAP).is_none() && kernel.router.lock().await.provider(CHEAP).is_some()
}

/// Ask a model for one reply for `task`, starting at the task's tier.
/// `start` overrides the starting tier (an escalation retry). A Strong call
/// while Claude Code is cooling fails at once with `parked_error`.
#[allow(clippy::too_many_arguments)]
pub async fn ask(kernel: &Arc<Kernel>, slug: &str, task: TaskKind, start: Option<Tier>, system: &str, prompt: &str, max_tokens: u32, secs: u64) -> Result<Reply> {
    let tier = start.unwrap_or(task.tier());
    let in_chars = system.len() + prompt.len();
    if tier == Tier::Code {
        return Err(Error::Other("a Code-tier task has no model".into()));
    }
    if tier == Tier::Cheap {
        let p = if cooling(CHEAP).is_none() { kernel.router.lock().await.provider(CHEAP) } else { None };
        if let Some(p) = p {
            let t0 = Instant::now();
            let req = ChatRequest { system: system.into(), messages: vec![Message { role: "user".into(), content: prompt.into() }], max_tokens };
            let r = tokio::time::timeout(std::time::Duration::from_secs(secs), p.complete(&req)).await;
            let r: std::result::Result<String, String> = match r {
                Ok(Ok(x)) => Ok(x.text),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("timed out".into()),
            };
            record(slug, task, Tier::Cheap, p.model(), in_chars, &r.as_ref().map(|t| t.len()).map_err(Clone::clone), t0);
            match r {
                Ok(text) if !text.trim().is_empty() => {
                    close(CHEAP);
                    return Ok(Reply { text, model: p.model().to_string(), tier: Tier::Cheap });
                }
                Ok(_) => {}
                Err(e) => match classify(&e) {
                    ErrClass::Wall(ep) => {
                        trip_wall(CHEAP, ep);
                    }
                    ErrClass::Transient => {
                        trip_transient(CHEAP);
                    }
                    ErrClass::Other => {}
                },
            }
        }
        if task.escalates_to() != Some(Tier::Strong) {
            return Err(Error::Other(format!("the cheap model could not do this {task:?} task")));
        }
    }
    strong(kernel, slug, task, system, prompt, max_tokens, secs).await
}

/// One Strong-tier reply: Claude Code on the player's plan.
async fn strong(kernel: &Arc<Kernel>, slug: &str, task: TaskKind, system: &str, prompt: &str, max_tokens: u32, secs: u64) -> Result<Reply> {
    let in_chars = system.len() + prompt.len();
    // A run on the OpenRouter backend: the same reply from OpenRouter, its
    // own breaker, the same wall handling (pause until the reset).
    if let Some(or) = super::openrouter::active() {
        let br = super::openrouter::BREAKER;
        if let Some(until) = cooling(br) {
            return Err(parked_error(br, until));
        }
        let t0 = Instant::now();
        let r = or.ask(system, prompt, Some(max_tokens.max(64)), secs).await;
        let rs: std::result::Result<usize, String> = r.as_ref().map(|(t, _, _)| t.len()).map_err(|e| e.text());
        let model = r.as_ref().map(|(_, m, _)| m.clone()).unwrap_or_else(|_| or.cfg.model.clone());
        let u = r.as_ref().map(|(_, _, u)| *u).unwrap_or_default();
        record_measured(slug, task, Tier::Strong, &model, in_chars, &rs, t0, &measure_mode().unwrap_or_else(|| "openrouter".into()), &u, 1);
        if task == TaskKind::WetVein {
            if let Ok(mut m) = MEASURED.lock() {
                m.push(u);
            }
        }
        return match r {
            Ok((text, model, _)) => {
                close(br);
                Ok(Reply { text, model: format!("OpenRouter · {model}"), tier: Tier::Strong })
            }
            Err(e) => {
                let s = e.text();
                if let ErrClass::Wall(ep) = classify(&s) {
                    let until = trip_wall(br, ep);
                    return Err(parked_error(br, until));
                }
                Err(Error::Other(s))
            }
        };
    }
    // Pinned to OpenRouter but its backend is gone: never Claude Code, never
    // the router's Claude API (fail loud).
    if let Some(e) = super::openrouter::claude_refusal("Strong-tier Claude call") {
        return Err(Error::Other(e));
    }
    let cool = cooling(STRONG);
    if super::claude_code::signed_in().await && cool.is_none() {
        let t0 = Instant::now();
        let r = match measure_mode() {
            // A/B runs read the usage block too (same argv, same prompt).
            Some(mode) => {
                let r = super::claude_code::ask_within_usage(system, prompt, secs).await;
                let rs: std::result::Result<usize, String> = r.as_ref().map(|(t, _, _)| t.len()).map_err(|e| e.to_string());
                let model = r.as_ref().map(|(_, m, _)| m.clone()).unwrap_or_else(|_| "claude-code".into());
                let u = r.as_ref().map(|(_, _, u)| *u).unwrap_or_default();
                record_measured(slug, task, Tier::Strong, &model, in_chars, &rs, t0, &mode, &u, 1);
                if task == TaskKind::WetVein {
                    if let Ok(mut m) = MEASURED.lock() {
                        m.push(u);
                    }
                }
                r.map(|(t, m, _)| (t, m))
            }
            None => {
                let r = super::claude_code::ask_within(system, prompt, secs).await;
                let rs: std::result::Result<usize, String> = r.as_ref().map(|(t, _)| t.len()).map_err(|e| e.to_string());
                let model = r.as_ref().map(|(_, m)| m.clone()).unwrap_or_else(|_| "claude-code".into());
                record(slug, task, Tier::Strong, &model, in_chars, &rs, t0);
                r
            }
        };
        return match r {
            Ok((text, model)) => {
                close(STRONG);
                Ok(Reply { text, model: format!("Claude Code · {}", model.trim_start_matches("claude-")), tier: Tier::Strong })
            }
            Err(e) => {
                let s = e.to_string();
                if let ErrClass::Wall(ep) = classify(&s) {
                    let until = trip_wall(STRONG, ep);
                    return Err(parked_error(STRONG, until));
                }
                Err(e)
            }
        };
    }
    // Claude Code is cooling (or not signed in): the API only when the
    // player turned overflow on, or when Claude Code isn't signed in at all
    // (the v1 behaviour: the router's selected model).
    let use_router = cool.is_none() || overflow_on();
    if !use_router {
        log_call(&CallRec { at: now_s(), slug: slug.into(), task, tier: Tier::Strong, model: "claude-code".into(), in_chars, out_chars: 0, ms: 0, outcome: "parked".into(), mode: None, in_tokens: None, cache_read_tokens: None, cache_create_tokens: None, out_tokens: None, turns: None });
        return Err(parked_error(STRONG, cool.unwrap_or_else(now_s)));
    }
    let (p, fell_back) = {
        let r = kernel.router.lock().await;
        if cool.is_some() {
            match r.provider("claude") {
                Some(p) => (p, false),
                None => return Err(parked_error(STRONG, cool.unwrap_or_else(now_s))),
            }
        } else {
            r.route()
        }
    };
    if fell_back || p.id() == "simulated" {
        return Err(Error::Other("no model is connected".into()));
    }
    let t0 = Instant::now();
    let req = ChatRequest { system: system.into(), messages: vec![Message { role: "user".into(), content: prompt.into() }], max_tokens };
    let r = p.complete(&req).await;
    let rs: std::result::Result<usize, String> = r.as_ref().map(|x| x.text.len()).map_err(|e| e.to_string());
    record(slug, task, Tier::Strong, p.model(), in_chars, &rs, t0);
    let x = r?;
    Ok(Reply { text: x.text, model: x.model, tier: Tier::Strong })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walls_and_blips_are_told_apart() {
        assert_eq!(classify("Claude Code: Claude AI usage limit reached|1797100000"), ErrClass::Wall(Some(1_797_100_000)));
        assert_eq!(classify("Claude Code: 5-hour limit reached ∙ resets 2pm"), ErrClass::Wall(None));
        assert_eq!(classify("HTTP status client error (429 Too Many Requests)"), ErrClass::Transient);
        assert_eq!(classify("API Error: 529 overloaded_error"), ErrClass::Transient);
        assert_eq!(classify("Claude Code took longer than 3 minutes on one step."), ErrClass::Transient);
        assert_eq!(classify("Not logged in"), ErrClass::Other);
        // A parked error reads as a wall with its reset time.
        let e = parked_error(STRONG, 1_797_100_060).to_string();
        assert_eq!(classify(&e), ErrClass::Wall(Some(1_797_100_060)));
        assert!(e.starts_with("Claude usage limit reached"), "Claude's park is worded as before");
        // An OpenRouter park: distinct words, still a wall with its reset time.
        let o = parked_error(super::super::openrouter::BREAKER, 1_797_100_060).to_string();
        assert!(o.starts_with("OpenRouter usage limit reached (parked"), "{o}");
        assert_eq!(classify(&o), ErrClass::Wall(Some(1_797_100_060)));
    }

    #[test]
    fn reset_epoch_needs_a_plausible_time() {
        assert_eq!(reset_epoch("limit|1797100000"), Some(1_797_100_000));
        assert_eq!(reset_epoch("a|12 b|1797100000x"), Some(1_797_100_000));
        assert_eq!(reset_epoch("limit|123"), None);
        assert_eq!(reset_epoch("limit|9999999999"), None);
        assert_eq!(reset_epoch("no bar"), None);
    }

    #[test]
    fn default_call_lines_carry_no_measurement_keys() {
        let rec = CallRec { at: 1, slug: "s".into(), task: TaskKind::WetVein, tier: Tier::Strong, model: "m".into(), in_chars: 2, out_chars: 3, ms: 4, outcome: "ok".into(), mode: None, in_tokens: None, cache_read_tokens: None, cache_create_tokens: None, out_tokens: None, turns: None };
        assert_eq!(serde_json::to_string(&rec).unwrap(), r#"{"at":1,"slug":"s","task":"wet_vein","tier":"strong","model":"m","in_chars":2,"out_chars":3,"ms":4,"outcome":"ok"}"#);
        let u = super::super::claude_code::Usage { input: 10, cache_read: 20, cache_create: 30, output: 5 };
        let j = serde_json::to_string(&rec.with_usage("session", &u, 7)).unwrap();
        assert!(j.contains(r#""mode":"session","in_tokens":10,"cache_read_tokens":20,"cache_create_tokens":30,"out_tokens":5,"turns":7"#), "{j}");
    }

    #[test]
    fn tiers_and_escalation() {
        assert_eq!(TaskKind::CompileCmd.tier(), Tier::Code);
        assert_eq!(TaskKind::DryDraft.tier(), Tier::Cheap);
        assert_eq!(TaskKind::WetVein.tier(), Tier::Strong);
        assert_eq!(TaskKind::DryDraft.escalates_to(), Some(Tier::Strong));
        assert_eq!(TaskKind::TriageFail.escalates_to(), None);
        assert_eq!(TaskKind::WetVein.escalates_to(), None);
    }

    #[test]
    fn breakers_cool_to_the_reset_and_close() {
        let p = "test-provider-breaker";
        let soon = now_s() + 3600;
        let until = trip_wall(p, Some(soon));
        assert_eq!(until, soon + WALL_SLACK_SECS);
        assert_eq!(cooling(p), Some(until));
        close(p);
        assert_eq!(cooling(p), None);
        // A past reset time still cools for the probe interval.
        let u2 = trip_wall(p, Some(1_600_000_000));
        assert!(u2 >= now_s() + WALL_NO_EPOCH_SECS - 2);
        close(p);
        let u3 = trip_transient(p);
        assert!(u3 > now_s());
        close(p);
    }
}
