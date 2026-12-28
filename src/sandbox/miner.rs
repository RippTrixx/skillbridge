//! Skill Miner: a mining operation over one cartridge.
//!
//! 1. PROSPECT (no AI): crawl the cartridge for every vein that can hold a
//!    skill: skills it already ships (any SKILL.md, hidden folders too), its
//!    docs pages, playbooks, examples, CLI entry points, package scripts and
//!    MCP servers. Shipped skills are gold already: they're copied as-is.
//! 2. MINE (P2): veins go to P2 in small batches with a fresh context each,
//!    and P2 writes one SKILL.md per capability it finds, proving what it can
//!    in the box.
//!    SkillBridge then runs each skill's verify script itself; only that
//!    proof makes a skill PROVEN. Unproven skills go back to P2 (PROVE).
//!    The program's own help list is part of wet: every command it lists
//!    that no wet skill covers yet becomes a wet vein (source to front end).
//!    Then DERIVE DRY (P2): each dry skill is the prompt a user types to use
//!    the program, derived only from wet skills and the source. SkillBridge
//!    checks every command, flag and path in a dry skill against the wet
//!    skills it names and the source, and rejects any that don't match.
//!    Every wet skill must end up with dry prompts.
//! 3. ASSAY: every skill is checked against the Agent Skills spec
//!    (agentskills.io/specification) and fixed where it can be.
//! 4. FINISH: skills go to the shared library (`.skill-library/skills/<name>/`,
//!    flat, as agents expect), the cartridge is labelled Finished and ejected.

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::coop::{self, Turn};
use super::{BoxLease, BoxOwner, CacheState, ParallelInfo, SandboxManager, SessionStatus};
use crate::error::Error;
use crate::kernel::Kernel;
use crate::workspace::WorkspaceManager;
use crate::Result;

pub const LIBRARY_DIR: &str = ".skill-library";

/// The user's library folder when set (`skillbridge --lib <path>`, an
/// absolute path); unset: `LIBRARY_DIR` under the cartridges root.
static LIBRARY_PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Point every real-library read and write at `path` (absolute). Set once,
/// before any library access; later calls are ignored.
pub fn set_library_path(path: &Path) {
    let _ = LIBRARY_PATH.set(path.display().to_string());
}

/// The real library folder, relative to the cartridges root (the default
/// `.skill-library`) or absolute (`set_library_path`).
pub fn real_lib() -> String {
    LIBRARY_PATH.get().cloned().unwrap_or_else(|| LIBRARY_DIR.to_string())
}

/// What a manifest or index calls the real library: its folder name, never
/// a path on the user's machine.
pub fn lib_label(lib: &str) -> String {
    if lib == real_lib() {
        Path::new(lib).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| LIBRARY_DIR.to_string())
    } else {
        lib.to_string()
    }
}
/// Shadow (bench) libraries are siblings named `.skill-library-<name>`.
pub const BENCH_PREFIX: &str = ".skill-library-";

tokio::task_local! {
    /// Set only inside a REPLAY job: the shadow library folder every library
    /// read and write of that job goes to instead of LIBRARY_DIR.
    static BENCH_LIB: String;
}

/// The library folder this task works on: the shadow one inside a REPLAY
/// job, the real one everywhere else.
pub fn lib_dir() -> String {
    BENCH_LIB.try_with(|s| s.clone()).unwrap_or_else(|_| real_lib())
}

/// Run `f` with every library read and write going to shadow library `lib`
/// (offline tools and tests: the dedup prune, the index).
pub fn with_lib<R>(lib: &str, f: impl FnOnce() -> R) -> R {
    BENCH_LIB.sync_scope(lib.to_string(), f)
}

/// True inside a REPLAY job (shadow library).
pub fn in_bench() -> bool {
    BENCH_LIB.try_with(|_| ()).is_ok()
}

/// A shadow library name is `.skill-library-<a-z0-9->` and never the real one.
pub fn valid_bench_name(n: &str) -> bool {
    n.strip_prefix(BENCH_PREFIX).is_some_and(|r| !r.is_empty() && r.len() <= 40 && r.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
}

#[path = "mastery.rs"]
mod mastery;
#[path = "gaploop.rs"]
mod gaploop;
// TEMPORARY: the shared-flag sweep (REPLAY `shared_flag_sweep`); remove with it.
#[path = "sweep.rs"]
mod sweep;
/// REPLAY `intent_loop` (gap loop only): one short agent session per intent.
#[path = "intent.rs"]
mod intent;
/// CARTRIDGE PACKAGE: `<library>/packages/<slug>/` (PURPOSE.md, USAGE.md,
/// manifest.json, copies of the proven skills). No model; never edits a skill.
#[path = "package.rs"]
pub mod package;
pub use mastery::ReplayOpts;
const SKILLS: &str = "skills";
const REPORTS: &str = "reports";
/// Fix log: one readable file per skill fix (`fixes/F101-<skill>.md`).
const FIXES: &str = "fixes";
/// First fix id.
const FIRST_FIX: u32 = 101;
/// Veins handed to P2 per batch, and steps it gets per batch.
const BATCH: usize = 6;
const BATCH_STEPS: usize = 14;
/// DRY: wet skills per one-shot batch. SkillBridge hands the model the wet
/// skills in full, so it writes instead of exploring the box.
const DRY_BATCH: usize = 3;
/// Most of one wet skill's text put in a dry prompt, and of the help list.
const DRY_WET_CHARS: usize = 60_000;
const DRY_HELP_CHARS: usize = 12_000;
/// Time for one dry reply (several skills with their scripts).
const DRY_TIMEOUT_SECS: u64 = 600;
/// Hard ceilings for one cartridge.
const MAX_VEINS: usize = 160;
const MAX_STEPS: usize = 400;
/// A big CLI lists hundreds of commands; each is a wet vein until a wet
/// skill covers it.
const MAX_HELP_VEINS: usize = 400;
/// How much source text the dry grounding check holds.
const SOURCE_CAP: usize = 96_000_000;
/// PROVE: unproven skills go back to P2 in small batches to get a verify
/// script; SkillBridge itself runs the script and sets the status.
const PROVE_BATCH: usize = 4;
const PROVE_STEPS: usize = 14;
const MAX_PROVE_STEPS: usize = 300;
/// Each verify.sh gets this long (`timeout 100`), as it always has, unless
/// its cartridge's run config sets `verify_timeout_secs` (`verify_secs`).
pub const VERIFY_SECS: u64 = 100;
/// Bounds on a run config's `verify_timeout_secs` (values outside are clamped).
pub const MIN_VERIFY_SECS: u64 = 10;
pub const MAX_VERIFY_SECS: u64 = 4 * 3600;
/// The box exec around a verify is this much longer than the verify's own
/// `timeout`, so the in-box `timeout` (exit 124) always fires first: with the
/// default 100 s that is the 120 s `EXEC_TIMEOUT_SECS`, as it always was.
pub const VERIFY_EXEC_SLACK_SECS: u64 = super::EXEC_TIMEOUT_SECS - VERIFY_SECS;

/// How long one verify.sh may run for a cartridge with run config `cfg`:
/// its `verify_timeout_secs` (clamped), else the engine default.
pub fn verify_secs_with(cfg: &super::runconfig::RunConfig) -> u64 {
    cfg.verify_timeout_secs.map(|s| s.clamp(MIN_VERIFY_SECS, MAX_VERIFY_SECS)).unwrap_or(VERIFY_SECS)
}

/// The box exec limit around a verify whose own `timeout` is `secs`.
pub fn verify_exec_secs(secs: u64) -> u64 {
    secs + VERIFY_EXEC_SLACK_SECS
}

/// The verify limit for the cartridge in box `id` (its run config), and the
/// box exec limit around it.
async fn box_verify_limits(sandbox: &SandboxManager, id: &str) -> (u64, u64) {
    let secs = match sandbox.get(id).await {
        Ok(s) => verify_secs_with(&super::runconfig::current(&s.slug)),
        Err(_) => VERIFY_SECS,
    };
    (secs, verify_exec_secs(secs))
}

// ------------------------------------------------------------------ parallel batches
//
// A prove or retest batch of one cartridge can run in several boxes at once:
// one queue of skills, each box (a worker) pulls the next one, and every
// skill's status still comes only from its own run in its own box. Box
// count: as many as the host has room for (CPU and memory left after a
// reserve for SkillBridge, thewire and the host itself), at most
// SKILLBRIDGE_MAX_BOXES (default 3), or what the call asks for (`workers`).

/// Default cap on boxes per batch (SKILLBRIDGE_MAX_BOXES overrides).
pub const DEFAULT_MAX_BOXES: usize = 3;
/// Never more boxes than this, whatever is asked.
pub const HARD_MAX_BOXES: usize = 8;
/// CPU kept free for the host (SkillBridge, thewire, cloudflared, sshd).
pub const RESERVE_CPUS: f32 = 1.0;
/// Box CPU caps may add up to this many times the CPU left after the
/// reserve and what other programs are using right now (load average): a
/// P2 skill spends most of its time waiting on the model, not computing,
/// and the CPU-heavy verifies take turns (`heavy_limit`).
pub const CPU_OVERCOMMIT: f32 = 2.0;
/// Memory kept free on top of what is already in use (MemAvailable
/// already leaves out every running program). Assume the host has no swap.
pub const RESERVE_MEM_MB: u64 = 1024;
/// What one box is expected to really use, for sizing: its cap if lower.
/// Measured: a REA box peaks near 0.7 GB in a Ghidra verify (cap 6 GB), so
/// 1.5 GB is twice that. SKILLBRIDGE_BOX_MEM_MB overrides.
pub const BOX_MEM_EST_MB: u64 = 1536;

fn box_mem_est(cap_mb: u32) -> u64 {
    let est = std::env::var("SKILLBRIDGE_BOX_MEM_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(BOX_MEM_EST_MB);
    est.min(cap_mb.max(256) as u64).max(256)
}
/// How long P2 waits before retrying a step that hit a rate limit.
const P2_BACKOFF_SECS: &[u64] = &[15, 30, 60, 120, 240];
/// A verify that last took at least this long (SKILLBRIDGE_HEAVY_VERIFY_SECS)
/// is CPU-heavy (Ghidra, jadx). A batch lets only so many of those run at
/// once (`heavy_limit`), so each gets its box's full CPU.
pub const HEAVY_VERIFY_SECS: u64 = 20;
/// A skill never timed yet counts as heavy when it mentions one of these.
/// How long the skill's last verify took, in ms (written next to verify.log).
pub const VERIFY_MS_FILE: &str = "verify.ms";

/// The cap on boxes per batch: SKILLBRIDGE_MAX_BOXES, else DEFAULT_MAX_BOXES.
pub fn max_boxes() -> usize {
    std::env::var("SKILLBRIDGE_MAX_BOXES").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(DEFAULT_MAX_BOXES).clamp(1, HARD_MAX_BOXES)
}

/// How many CPU-heavy verifies a batch runs at once: as many as the host's
/// cores hold at the box's full CPU cap (4 cores, 2-CPU boxes: 2), so heavy
/// verifies never share CPU; SKILLBRIDGE_HEAVY_VERIFIES overrides.
pub fn heavy_limit(info: &ParallelInfo) -> usize {
    let auto = (info.host_cpus / if info.box_cpus > 0.0 { info.box_cpus } else { 1.0 }).floor() as usize;
    std::env::var("SKILLBRIDGE_HEAVY_VERIFIES").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(auto).clamp(1, HARD_MAX_BOXES)
}

fn heavy_secs() -> u64 {
    std::env::var("SKILLBRIDGE_HEAVY_VERIFY_SECS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(HEAVY_VERIFY_SECS)
}

/// A skill whose verify is CPU-heavy: its last verify took HEAVY_VERIFY_SECS
/// or more, or (never timed) its SKILL.md or scripts name one of its
/// cartridge's `heavy_words` (run config). Learned from the skill's own
/// runs, so it stays right as skills change.
pub fn heavy_skill(dir: &Path) -> bool {
    let slug = std::fs::read_to_string(dir.join("SKILL.md")).ok().and_then(|m| meta(&parse_front(&m), "skillbridge-cartridge").map(str::to_string)).unwrap_or_default();
    heavy_skill_with(dir, &super::runconfig::current(&slug).heavy_words)
}

pub fn heavy_skill_with(dir: &Path, heavy_words: &[String]) -> bool {
    if let Some(ms) = std::fs::read_to_string(dir.join("assets").join(VERIFY_MS_FILE)).ok().and_then(|t| t.trim().parse::<u64>().ok()) {
        return ms >= heavy_secs() * 1000;
    }
    let mut t = std::fs::read_to_string(dir.join("SKILL.md")).unwrap_or_default();
    if let Ok(rd) = std::fs::read_dir(dir.join("scripts")) {
        for e in rd.flatten() {
            t.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
        }
    }
    let t = t.to_lowercase();
    heavy_words.iter().any(|w| !w.is_empty() && t.contains(&w.to_lowercase()))
}

/// How many boxes a batch runs in, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkerPick {
    pub workers: usize,
    pub why: String,
}

/// Pick the box count for a batch of `todo` skills. Pure: unit tested.
/// `requested` (the call's `workers`) wins over the host check, but never
/// over a missing Quick Load cache (each box would install from scratch)
/// and never past HARD_MAX_BOXES or the number of skills.
pub fn pick_workers(todo: usize, info: &ParallelInfo, cap: usize, requested: Option<usize>) -> WorkerPick {
    let one = |why: String| WorkerPick { workers: 1, why };
    if todo <= 1 {
        return one("one skill".into());
    }
    if info.cache == CacheState::Missing {
        return one("no shared Quick Load cache for this cartridge right now, so extra boxes would each install from scratch".into());
    }
    if let Some(n) = requested {
        let n = n.clamp(1, HARD_MAX_BOXES).min(todo);
        return WorkerPick { workers: n, why: format!("{n} asked for") };
    }
    if !info.isolated {
        return one("local runtime: the host is the box".into());
    }
    let box_cpus = if info.box_cpus > 0.0 { info.box_cpus } else { 1.0 };
    // Load from programs outside the boxes (the boxes' own caps are counted
    // separately).
    let others = (info.load1 - info.live_box_cpus).max(0.0);
    let cpu_room = ((info.host_cpus - RESERVE_CPUS - others).max(0.0) * CPU_OVERCOMMIT - info.live_box_cpus).max(0.0);
    let by_cpu = (cpu_room / box_cpus).floor() as usize;
    let est = box_mem_est(info.box_memory_mb);
    let by_mem = if info.mem_available_mb == 0 { cap } else { (info.mem_available_mb.saturating_sub(RESERVE_MEM_MB) / est) as usize };
    let n = by_cpu.min(by_mem).min(cap).min(todo).max(1);
    WorkerPick {
        workers: n,
        why: format!(
            "CPU room for {by_cpu} ({} cores, {RESERVE_CPUS} kept free, load {:.1} from other programs, x{CPU_OVERCOMMIT}, {} per box), memory for {by_mem} ({} MB free, {RESERVE_MEM_MB} MB kept, ~{est} MB per box), cap {cap}",
            info.host_cpus, others, box_cpus, info.mem_available_mb
        ),
    }
}

/// Poll every future to the end in this task (no spawning: a panic in any
/// one unwinds the whole job, which drops every box lease).
async fn join_all<F: Future<Output = ()>>(futs: Vec<F>) {
    let mut futs: Vec<Option<Pin<Box<F>>>> = futs.into_iter().map(|f| Some(Box::pin(f))).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for slot in futs.iter_mut() {
            if let Some(f) = slot {
                if f.as_mut().poll(cx).is_ready() {
                    *slot = None;
                } else {
                    pending = true;
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await
}

/// One unit of a batch's queue.
#[derive(Debug, Clone)]
enum Item {
    /// Re-test one library skill (P2 first when the batch has p2).
    Retest(String),
    /// Prove: run the verify script a skill already has.
    Verify(String),
    /// Prove: P2 writes scripts for these skills (batch i of n), then
    /// SkillBridge runs them.
    ProveP2(Vec<String>, usize, usize),
}

impl Item {
    fn needs_p2(&self, p2: bool) -> bool {
        match self {
            Item::Retest(_) => p2,
            Item::Verify(_) => false,
            Item::ProveP2(..) => true,
        }
    }
    fn names(&self) -> Vec<String> {
        match self {
            Item::Retest(n) | Item::Verify(n) => vec![n.clone()],
            Item::ProveP2(v, _, _) => v.clone(),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum BatchKind {
    Retest,
    Prove,
}

/// What the workers of one batch share.
struct Pool {
    slug: String,
    kind: BatchKind,
    p2: bool,
    shared: bool,
    workers: usize,
    queue: std::sync::Mutex<VecDeque<Item>>,
    /// P2 hit the usage limit (or a rate limit that outlasted the backoff):
    /// no more P2 work; skills not run keep their status.
    p2_stopped: AtomicBool,
    /// Stop every worker (P2 not connected, or a library write failed).
    halt: AtomicBool,
    error: std::sync::Mutex<Option<Error>>,
    done: AtomicUsize,
    steps: AtomicUsize,
    recycled: AtomicUsize,
    /// Skills whose P2 run the usage limit cut off: left as they were.
    limit_skipped: std::sync::Mutex<Vec<String>>,
    tally: std::sync::Mutex<std::collections::BTreeMap<String, usize>>,
    boxes: std::sync::Mutex<Vec<Option<String>>>,
    /// Turns for CPU-heavy verifies across this batch's boxes.
    gate: Arc<tokio::sync::Semaphore>,
}

impl Pool {
    fn pop(&self) -> Option<Item> {
        let mut q = self.queue.lock().unwrap();
        let it = q.pop_front()?;
        if it.needs_p2(self.p2) && self.p2_stopped.load(Ordering::SeqCst) {
            q.push_front(it);
            return None;
        }
        Some(it)
    }
    fn fail(&self, e: Error) {
        self.halt.store(true, Ordering::SeqCst);
        let mut g = self.error.lock().unwrap();
        if g.is_none() {
            *g = Some(e);
        }
    }
    fn count(&self, st: &str) {
        *self.tally.lock().unwrap().entry(st.to_string()).or_default() += 1;
    }
    fn left(&self) -> Vec<String> {
        self.queue.lock().unwrap().iter().flat_map(|i| i.names()).collect()
    }
}
/// A prove/retest batch swaps a broken box for a fresh one at most this many
/// times; after that it stops and leaves the rest of the skills as they were.
const MAX_RECYCLES: usize = 3;

// ------------------------------------------------------------------ data

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct FinishedInfo {
    pub finished_at_ms: u64,
    pub skills: Vec<String>,
    #[serde(default)]
    pub verdict: String,
}

pub fn finished_info(state_dir: &Path) -> Option<FinishedInfo> {
    serde_json::from_str(&std::fs::read_to_string(state_dir.join("finished.json")).ok()?).ok()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Vein {
    /// shipped-skill | docs | playbook | example | cli | script | mcp | readme
    pub kind: String,
    /// Path inside the cartridge (relative), or a command for `script`.
    pub path: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MinedSkill {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub use_when: String,
    pub verified: bool,
    /// pass (SkillBridge ran its verify script) | fail | needs | reference | untested | shipped
    pub status: String,
    /// The vein it came from.
    pub vein: String,
    /// Why it failed, or what gear it needs.
    pub note: String,
    /// wet (knows the source) | dry (how to use the installed program)
    pub kind: String,
    /// For a dry skill: the wet skills it was derived from.
    pub wet: Vec<String>,
    /// Fix log ids (F101, F102...) recorded on this skill.
    pub fixes: Vec<String>,
    /// How to run the job with no model, once SkillBridge proved it
    /// (`scripts/run.sh <file>`); empty when the skill has no proven run.sh.
    pub run: String,
    /// When SkillBridge's verify run proved its current pass (epoch ms: the
    /// time of that run's assets/verify.log); None unless the status is pass.
    pub proved_ms: Option<u64>,
    /// Proven and served by the Gateway now (its cartridge is on and the
    /// skill is one of its tools or prompts). Only the skill-list route
    /// fills it; false elsewhere.
    pub served: bool,
    /// `<cartridge>/<command family>` from the index (SKILL.md metadata).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Index rank 0-100 (a label; only verify sets a status). Only the
    /// skill-list and search routes fill it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<u32>,
    /// Index labels (duplicate-of, claims-unexercised, heavy, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Why it is quarantined (status quarantined).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quarantine: Vec<String>,
    /// The user asks it answers: its intents.md, else its `## Prompts` lines (skillindex::intents_in).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intents: Vec<String>,
}

// ------------------------------------------------------------------ front matter

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Front {
    pub name: String,
    pub description: String,
    pub meta: Vec<(String, String)>,
    pub other: Vec<String>,
    pub body: String,
}

fn unquote(v: &str) -> String {
    let t = v.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        return unescape_once(&t[1..t.len() - 1]);
    }
    t.trim_matches('"').trim_matches('\'').to_string()
}

/// Undo one round of `yaml_str` escaping (`\\` and `\"`).
fn unescape_once(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\' && matches!(it.peek(), Some('\\') | Some('"')) {
            out.push(it.next().unwrap_or('\\'));
        } else {
            out.push(c);
        }
    }
    out
}

/// A value that was escaped again on every save, back to its first form.
fn collapse_escapes(v: &str) -> String {
    let mut v = v.to_string();
    while v.contains("\\\\") || v.contains("\\\"") {
        let n = unescape_once(&v);
        if n == v {
            break;
        }
        v = n;
    }
    v
}

/// One-time repair: before 2026-12-12 front matter was escaped again on every
/// save and never unescaped, so backslashes doubled (`\\\\\\\"`).
const ESCAPE_REPAIR_MARK: &str = ".escape-repair-v1";
fn repair_escapes(root: &Path) {
    let lib = root.join(lib_dir());
    if lib.join(ESCAPE_REPAIR_MARK).exists() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(lib.join(SKILLS)) else { return };
    for s in rd.flatten() {
        let p = s.path().join("SKILL.md");
        let Ok(md) = std::fs::read_to_string(&p) else { continue };
        let mut f = parse_front(&md);
        let d = collapse_escapes(&f.description);
        let mut changed = d != f.description;
        f.description = d;
        for (_, v) in f.meta.iter_mut() {
            let n = collapse_escapes(v);
            if n != *v {
                *v = n;
                changed = true;
            }
        }
        if changed {
            let _ = std::fs::write(&p, render_front(&f));
        }
    }
    let _ = std::fs::write(lib.join(ESCAPE_REPAIR_MARK), "front matter escapes repaired\n");
}

/// Split a SKILL.md into its YAML front matter (the keys we care about) and body.
pub fn parse_front(md: &str) -> Front {
    let mut f = Front::default();
    let t = md.trim_start_matches('\u{feff}');
    let Some(rest) = t.strip_prefix("---") else {
        f.body = md.to_string();
        return f;
    };
    let Some(end) = rest.find("\n---") else {
        f.body = md.to_string();
        return f;
    };
    let head = &rest[..end];
    f.body = rest[end + 4..].trim_start_matches(['-', '\r']).trim_start_matches('\n').to_string();
    let mut in_meta = false;
    let mut last_desc = false;
    for l in head.lines() {
        if l.trim().is_empty() {
            continue;
        }
        let indented = l.starts_with(' ') || l.starts_with('\t');
        if in_meta && indented {
            if let Some((k, v)) = l.trim().split_once(':') {
                f.meta.push((super::legacy::key(k.trim()).into_owned(), unquote(v)));
            }
            continue;
        }
        if last_desc && indented {
            if !f.description.is_empty() {
                f.description.push(' ');
            }
            f.description.push_str(l.trim());
            continue;
        }
        in_meta = false;
        last_desc = false;
        if let Some(v) = l.strip_prefix("name:") {
            f.name = unquote(v);
        } else if let Some(v) = l.strip_prefix("description:") {
            let v = v.trim();
            f.description = if v == ">" || v == "|" || v == ">-" || v == "|-" { String::new() } else { unquote(v) };
            last_desc = true;
        } else if l.trim_end() == "metadata:" {
            in_meta = true;
        } else {
            f.other.push(l.to_string());
        }
    }
    f
}

fn yaml_str(v: &str) -> String {
    format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn render_front(f: &Front) -> String {
    let mut s = format!("---\nname: {}\ndescription: {}\n", f.name, yaml_str(&f.description));
    for o in &f.other {
        s.push_str(o);
        s.push('\n');
    }
    if !f.meta.is_empty() {
        s.push_str("metadata:\n");
        for (k, v) in &f.meta {
            s.push_str(&format!("  {k}: {}\n", yaml_str(v)));
        }
    }
    s.push_str("---\n\n");
    s.push_str(f.body.trim_start());
    s
}

/// A spec-valid skill name: lowercase a-z0-9 and single hyphens, 1-64 chars.
pub fn spec_name(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.trim().to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let mut out: String = out.trim_matches('-').chars().take(64).collect();
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "skill".into()
    } else {
        out
    }
}

pub fn meta<'a>(f: &'a Front, k: &str) -> Option<&'a str> {
    f.meta.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
}

pub(crate) fn del_meta(f: &mut Front, k: &str) {
    f.meta.retain(|(a, _)| a != k);
}

pub(crate) fn set_meta(f: &mut Front, k: &str, v: &str) {
    if let Some(e) = f.meta.iter_mut().find(|(a, _)| a == k) {
        e.1 = v.to_string();
    } else {
        f.meta.push((k.to_string(), v.to_string()));
    }
}

/// Status of a skill: metadata first, then a legacy `Verified:` line.
/// `pass` only counts with SkillBridge's own proof on it: a model saying it
/// passed isn't proof.
pub(crate) fn status_of(f: &Front) -> String {
    if let Some(s) = meta(f, "skillbridge-verified") {
        let s = s.to_lowercase();
        if s == "pass" && meta(f, "skillbridge-proof").is_none() {
            return "untested".into();
        }
        return s;
    }
    let b = f.body.to_lowercase();
    if b.contains("verified: pass") || b.contains("verified: yes") {
        "pass".into()
    } else if b.contains("verified: fail") {
        "fail".into()
    } else {
        "untested".into()
    }
}

/// wet unless the skill says it's dry.
pub(crate) fn kind_of(f: &Front) -> String {
    if meta(f, "skillbridge-kind").is_some_and(|k| k.trim().eq_ignore_ascii_case("dry")) {
        "dry".into()
    } else {
        "wet".into()
    }
}

/// A metadata value holding a list ("a, b" or "a b").
pub(crate) fn list_meta(f: &Front, k: &str) -> Vec<String> {
    meta(f, k).map(|v| v.split([',', ' ']).map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect()).unwrap_or_default()
}

fn use_when(f: &Front) -> String {
    let d = &f.description;
    d.to_lowercase().find("use when").map(|i| d[i..].to_string()).unwrap_or_else(|| d.clone())
}

/// Bring one skill folder up to the Agent Skills spec. Returns its final
/// folder name, or None when it can't be a skill (no usable description).
pub fn assay(dir: &Path, slug: &str, vein: Option<&str>) -> Option<String> {
    let p = dir.join("SKILL.md");
    let md = std::fs::read_to_string(&p).ok()?;
    let mut f = parse_front(&md);
    let folder = dir.file_name()?.to_string_lossy().to_string();
    let name = spec_name(if f.name.is_empty() { &folder } else { &f.name });
    f.name = name.clone();
    if f.description.trim().is_empty() {
        // First prose line of the body is better than nothing.
        f.description = f.body.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("```")).unwrap_or("").to_string();
    }
    if f.description.trim().is_empty() {
        return None;
    }
    if f.description.chars().count() > 1024 {
        f.description = f.description.chars().take(1021).collect::<String>() + "...";
    }
    let st = status_of(&f);
    set_meta(&mut f, "skillbridge-verified", &st);
    set_meta(&mut f, "skillbridge-cartridge", slug);
    let k = kind_of(&f);
    set_meta(&mut f, "skillbridge-kind", &k);
    if let Some(v) = vein {
        if meta(&f, "skillbridge-vein").is_none() {
            set_meta(&mut f, "skillbridge-vein", v);
        }
    }
    // Legacy `example/` folder -> spec `assets/examples/`.
    let ex = dir.join("example");
    if ex.is_dir() && !dir.join("assets").join("examples").exists() {
        let _ = std::fs::create_dir_all(dir.join("assets"));
        let _ = std::fs::rename(&ex, dir.join("assets").join("examples"));
        f.body = f.body.replace("example/", "assets/examples/");
    }
    let _ = std::fs::write(&p, render_front(&f));
    if name != folder {
        let to = dir.with_file_name(&name);
        if !to.exists() && std::fs::rename(dir, &to).is_ok() {
            return Some(name);
        }
        return Some(folder);
    }
    Some(name)
}

// ------------------------------------------------------------------ prospect

const SKIP_DIRS: &[&str] = &["node_modules", ".git", "target", "dist", "build", "vendor", "third_party", "state", "__pycache__", ".venv", "venv", ".next", "coverage", "licenses"];

fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 6 || out.len() > 4000 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut ents: Vec<_> = rd.flatten().collect();
    ents.sort_by_key(|e| e.file_name());
    for e in ents {
        let n = e.file_name().to_string_lossy().to_string();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if SKIP_DIRS.contains(&n.as_str()) || (dir == root && n == "out") || (dir == root && n == ".dos" && in_bench()) {
                continue;
            }
            walk(root, &e.path(), depth + 1, out);
        } else {
            out.push(e.path());
        }
    }
}

fn first_heading(p: &Path) -> String {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|t| t.lines().find(|l| l.starts_with('#')).map(|l| l.trim_start_matches('#').trim().to_string()))
        .unwrap_or_default()
}

/// Every vein in the cartridge, shipped skills first.
pub fn prospect(cart: &Path) -> Vec<Vein> {
    let mut files = vec![];
    walk(cart, cart, 0, &mut files);
    let rel = |p: &Path| p.strip_prefix(cart).unwrap_or(p).to_string_lossy().replace('\\', "/");
    let mut v: Vec<Vein> = vec![];
    let mut seen_skill_names = std::collections::HashSet::new();
    for p in &files {
        if p.file_name().is_some_and(|n| n == "SKILL.md") {
            let f = parse_front(&std::fs::read_to_string(p).unwrap_or_default());
            let dir_name = p.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let name = spec_name(if f.name.is_empty() { &dir_name } else { &f.name });
            if seen_skill_names.insert(name.clone()) {
                v.push(Vein { kind: "shipped-skill".into(), path: rel(p), title: name });
            }
        }
    }
    for p in &files {
        let r = rel(p);
        let lower = r.to_lowercase();
        let n = p.file_name().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
        let md = n.ends_with(".md") || n.ends_with(".mdx");
        let kind = if n == "skill.md" {
            continue;
        } else if n == "server.json" || n == "mcp.json" || n == ".mcp.json" {
            "mcp"
        } else if md && (lower.starts_with("docs/") || lower.starts_with("doc/") || lower.starts_with("documentation/") || lower.starts_with("guides/") || lower.contains("/docs/")) {
            if ["changelog", "license", "contributing", "code_of_conduct", "security"].iter().any(|k| n.contains(k)) {
                continue;
            }
            "docs"
        } else if md && lower.starts_with("playbooks/") {
            "playbook"
        } else if lower.starts_with("examples/") || lower.starts_with("example/") || lower.starts_with("recipes/") || lower.starts_with("cookbook/") {
            if !(md || n.ends_with(".sh") || n.ends_with(".py") || n.ends_with(".js") || n.ends_with(".mjs") || n.ends_with(".ts") || n.ends_with(".json")) {
                continue;
            }
            "example"
        } else if n == "llms.txt" || n == "agents.md" || n == "claude.md" {
            "guide"
        } else {
            continue;
        };
        v.push(Vein { kind: kind.into(), title: if md { first_heading(p) } else { String::new() }, path: r });
    }
    // CLI entry points and scripts from package.json / pyproject.
    if let Ok(t) = std::fs::read_to_string(cart.join("package.json")) {
        if let Ok(j) = serde_json::from_str::<serde_json::Value>(&t) {
            match &j["bin"] {
                serde_json::Value::String(s) => v.push(Vein { kind: "cli".into(), path: s.clone(), title: j["name"].as_str().unwrap_or("cli").into() }),
                serde_json::Value::Object(m) => {
                    for (k, p) in m {
                        v.push(Vein { kind: "cli".into(), path: p.as_str().unwrap_or("").into(), title: k.clone() });
                    }
                }
                _ => {}
            }
            if let Some(m) = j["scripts"].as_object() {
                for (k, c) in m.iter().take(20) {
                    if ["test", "lint", "build", "prepare", "postinstall", "preinstall", "format", "typecheck", "clean"].iter().any(|x| k.starts_with(x)) {
                        continue;
                    }
                    v.push(Vein { kind: "script".into(), path: c.as_str().unwrap_or("").into(), title: format!("npm run {k}") });
                }
            }
        }
    }
    if let Ok(t) = std::fs::read_to_string(cart.join("pyproject.toml")) {
        if let Some(i) = t.find("[project.scripts]") {
            for l in t[i..].lines().skip(1).take_while(|l| !l.starts_with('[')) {
                if let Some((k, c)) = l.split_once('=') {
                    v.push(Vein { kind: "cli".into(), path: unquote(c), title: unquote(k) });
                }
            }
        }
    }
    v.push(Vein { kind: "readme".into(), path: "README.md".into(), title: "README".into() });
    v.truncate(MAX_VEINS);
    v
}

// ------------------------------------------------------------------ dry prospect

/// Commands a program's own `--help` lists: indented rows under any header
/// ending in "commands" (Commands:, Analysis commands:, Subcommands:).
pub fn parse_help_commands(help: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    let mut on = false;
    for l in help.lines() {
        let t = l.trim();
        if t.is_empty() {
            continue;
        }
        if !(l.starts_with(' ') || l.starts_with('\t')) {
            let h = t.trim_end_matches(':').trim().to_lowercase();
            on = (h.ends_with("commands") || h.ends_with("integrations")) && h.len() < 40;
            continue;
        }
        if !on {
            continue;
        }
        let mut it = t.splitn(2, char::is_whitespace);
        let name = it.next().unwrap_or("").trim_end_matches(',');
        let desc = it.next().unwrap_or("").trim();
        let ok = name.chars().next().is_some_and(|c| c.is_ascii_lowercase()) && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c)) && name != "help";
        if ok && !out.iter().any(|(n, _)| n == name) {
            out.push((name.to_string(), desc.to_string()));
        }
    }
    out
}

fn word_ok(w: &str) -> bool {
    !w.is_empty() && w.len() < 64 && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// CLI names the cartridge declares (package.json bin, pyproject scripts).
pub fn declared_bins(cart: &Path) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    prospect_cli_names(cart).into_iter().filter(|n| word_ok(n) && seen.insert(n.clone())).collect()
}

fn prospect_cli_names(cart: &Path) -> Vec<String> {
    let mut v = vec![];
    if let Ok(j) = std::fs::read_to_string(cart.join("package.json")).map(|t| serde_json::from_str::<serde_json::Value>(&t).unwrap_or_default()) {
        match &j["bin"] {
            serde_json::Value::String(_) => v.push(j["name"].as_str().unwrap_or("").rsplit('/').next().unwrap_or("").to_string()),
            serde_json::Value::Object(m) => v.extend(m.keys().cloned()),
            _ => {}
        }
    }
    if let Ok(t) = std::fs::read_to_string(cart.join("pyproject.toml")) {
        if let Some(i) = t.find("[project.scripts]") {
            for l in t[i..].lines().skip(1).take_while(|l| !l.starts_with('[')) {
                if let Some((k, _)) = l.split_once('=') {
                    v.push(unquote(k));
                }
            }
        }
    }
    v
}

/// Run in the box: every installed command's own help, and the gear.
/// Shims with the same content (aliases) are read once.
pub fn dry_scan_script(names: &[String]) -> String {
    let names: Vec<&str> = names.iter().map(String::as_str).filter(|n| word_ok(n)).collect();
    format!(
        "seen=''; emit() {{ p=$(command -v \"$1\" 2>/dev/null || echo \"$1\"); [ -f \"$p\" ] && [ -x \"$p\" ] || return 0; h=$(md5sum < \"$p\" | cut -c1-32); case \" $seen \" in *\" $h \"*) return 0;; esac; seen=\"$seen $h\"; echo \"@@BIN $(basename \"$1\")\"; timeout 20 \"$p\" --help 2>&1 | head -400; }}; \
for b in /cartridge/.dos/bin/*; do emit \"$b\"; done; for n in {}; do emit \"$n\"; done; \
for g in /cartridge/.dos/gear/*; do [ -d \"$g\" ] && echo \"@@GEAR $(basename \"$g\")\"; done; true",
        if names.is_empty() { "''".to_string() } else { names.join(" ") }
    )
}

/// Wet veins from the program's own help list: its top-level usage and
/// every command it lists.
pub fn help_veins(scan: &str) -> Vec<Vein> {
    let mut v: Vec<Vein> = vec![];
    let mut bin = String::new();
    let mut help = String::new();
    let flush = |bin: &str, help: &str, v: &mut Vec<Vein>| {
        if bin.is_empty() {
            return;
        }
        v.push(Vein { kind: "cli".into(), path: format!("help:{bin}"), title: format!("`{bin} --help`: top-level usage") });
        for (c, d) in parse_help_commands(help) {
            v.push(Vein { kind: "command".into(), path: format!("{bin} {c}"), title: format!("`{bin} {c} --help`: {d}") });
        }
    };
    for l in scan.lines() {
        if let Some(b) = l.strip_prefix("@@BIN ") {
            flush(&bin, &help, &mut v);
            bin = b.trim().to_string();
            help.clear();
        } else if l.starts_with("@@GEAR ") {
            flush(&bin, &help, &mut v);
            bin.clear();
            help.clear();
        } else if !bin.is_empty() {
            help.push_str(l);
            help.push('\n');
        }
    }
    flush(&bin, &help, &mut v);
    let mut seen = std::collections::HashSet::new();
    v.retain(|x| seen.insert(x.path.clone()));
    v.truncate(MAX_HELP_VEINS);
    v
}

/// FLAG VEINS: the system prompt of the one grouping call.
const FLAG_GROUP_SYSTEM: &str = "You group a command-line program's flags into groups of related flags. Reply with JSON only.";

/// FLAG VEINS: the flag groups of every command of the top-level scan that
/// lists no subcommands but at least `coverage::FLAG_VEIN_MIN` flags. Per
/// command: the saved surface's groups when they still hold exactly its
/// flags (no call); else the help's own section headings; else ONE model
/// call (`ask`), validated so every flag is in exactly one group; an invalid
/// or failed grouping falls back to in-order groups and says so. Returns the
/// groups and the log lines.
pub async fn group_flags<F, Fut>(help: &str, prior: &[super::coverage::FlagGroup], ask: F) -> (Vec<super::coverage::FlagGroup>, Vec<String>)
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = std::result::Result<String, String>>,
{
    use super::coverage as cov;
    let mut out = vec![];
    let mut log = vec![];
    for (bin, sec, all) in cov::flag_cmds(help) {
        let head = format!("flag veins: `{bin}` lists no subcommands and {} flags", all.len());
        let saved: Vec<cov::FlagGroup> = prior.iter().filter(|g| g.bin == bin).cloned().collect();
        let pairs: Vec<(String, Vec<String>)> = saved.iter().map(|g| (g.name.clone(), g.flags.clone())).collect();
        if !saved.is_empty() && cov::validate_flag_groups(&all, &pairs, usize::MAX).is_ok() {
            log.push(format!("{head}: kept the saved surface's {} flag groups ({})", saved.len(), saved[0].source));
            out.extend(saved);
            continue;
        }
        if let Some(g) = cov::heading_flag_groups(&bin, &sec) {
            log.push(format!("{head}: grouped by its help's own section headings into {} flag veins", g.len()));
            out.extend(g);
            continue;
        }
        let r = ask(cov::flag_group_prompt(&bin, &sec, &all)).await.and_then(|reply| cov::parse_flag_groups(&reply, &bin, &all));
        match r {
            Ok(g) => {
                log.push(format!("{head}: grouped by one model call into {} flag veins ({})", g.len(), g.iter().map(|x| format!("{} {}", x.name, x.flags.len())).collect::<Vec<_>>().join(", ")));
                out.extend(g);
            }
            Err(why) => {
                let g = cov::in_order_flag_groups(&bin, &all);
                log.push(format!("{head}: FLAG GROUPING FAILED ({}); using {} in-order groups of up to {} flags", clip_line(&why, 200), g.len(), cov::FLAG_FALLBACK_CHUNK));
                out.extend(g);
            }
        }
    }
    (out, log)
}

/// FLAG VEINS: the one grouping call on the run's backend. backend=openrouter
/// (or a job pinned to it): the run's OpenRouter model, never Claude (a lost
/// backend is refused). Otherwise the Cheap tier, or the Strong tier when no
/// Cheap model is set up.
pub(crate) async fn flag_group_ask(kernel: &Arc<Kernel>, slug: &str, prompt: &str) -> std::result::Result<String, String> {
    use super::taskroute::{self as tr, TaskKind, Tier};
    let start = if super::openrouter::active().is_some() || super::openrouter::pinned() || !tr::cheap_ready(kernel).await { Tier::Strong } else { Tier::Cheap };
    tr::ask(kernel, slug, TaskKind::Describe, Some(start), FLAG_GROUP_SYSTEM, prompt, 4000, 120).await.map(|r| r.text).map_err(|e| e.to_string())
}

/// Is this help vein already covered by a wet skill's text?
pub fn covered(vein: &Vein, wet_text: &str) -> bool {
    match vein.kind.as_str() {
        "command" => mentions_command(wet_text, &vein.path),
        "cli" => vein.path.strip_prefix("help:").is_some_and(|b| wet_text.contains(&format!("{b} --help"))),
        _ => false,
    }
}

/// `text` names the command `cmd` (`rea inspect`) as whole tokens: not as
/// the start of a longer command (`rea inspect-macho`) or inside a word.
pub fn mentions_command(text: &str, cmd: &str) -> bool {
    if cmd.is_empty() {
        return false;
    }
    let tok = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut from = 0;
    while let Some(i) = text[from..].find(cmd) {
        let at = from + i;
        let end = at + cmd.len();
        let before_ok = !text[..at].ends_with(tok);
        let after_ok = !text[end..].starts_with(tok);
        if before_ok && after_ok {
            return true;
        }
        from = end;
    }
    false
}

/// Every file of a skill folder as one text (SKILL.md, references, scripts).
/// The verify run's frozen script (scripts byproduct) is left out.
fn skill_text(dir: &Path) -> String {
    let mut files = vec![];
    walk(dir, dir, 0, &mut files);
    let mut t = String::new();
    for f in files {
        if std::fs::metadata(&f).map(|m| m.len() < 2_000_000).unwrap_or(false) {
            if let Ok(x) = std::fs::read_to_string(&f) {
                if x.contains(super::probe::BYPRODUCT_TAG) && super::probe::byproduct_valid(&x) {
                    continue;
                }
                t.push_str(&x);
                t.push('\n');
            }
        }
    }
    t
}

const SHELL_WORDS: &[&str] = &[
    "cd", "ls", "cat", "echo", "printf", "mkdir", "cp", "mv", "rm", "touch", "grep", "sed", "awk", "head", "tail", "jq", "find", "test", "export", "bash", "sh", "wc", "sort", "uniq", "tee", "xargs", "chmod", "set", "if", "then", "else", "fi", "for", "do", "done", "while", "unzip", "zip", "tar", "file", "less", "diff", "command", "which", "env", "source", "[", "[[", "true", "false", "exit", "cut", "tr", "basename", "dirname", "sudo",
];

/// Every command, subcommand, flag and path a dry skill tells an agent to
/// use, from its code (fenced blocks and `inline code`). Prompts, Output,
/// When NOT to use, Carried out by and Errors are words, not claims.
pub fn claims(md: &str, bins: &[String]) -> Vec<String> {
    let body = parse_front(md).body;
    let mut code: Vec<String> = vec![];
    let mut in_prompts = false;
    let mut fence = false;
    for l in body.lines() {
        let t = l.trim();
        if t.starts_with("```") {
            fence = !fence;
            continue;
        }
        if !fence && t.starts_with('#') {
            let h = t.trim_start_matches('#').trim().to_lowercase();
            in_prompts = ["prompt", "output", "example output", "sample output", "when not", "carried out", "errors"].iter().any(|w| h.starts_with(w));
            continue;
        }
        if in_prompts {
            continue;
        }
        if fence {
            code.push(t.trim_start_matches("$ ").to_string());
        } else {
            let mut parts = t.split('`');
            parts.next();
            while let Some(c) = parts.next() {
                code.push(c.to_string());
                parts.next();
            }
        }
    }
    let mut out: Vec<String> = vec![];
    let mut add = |x: String| {
        if !out.contains(&x) {
            out.push(x);
        }
    };
    let clean = |w: &str| w.trim_matches(|c: char| "\"'`,;()".contains(c)).to_string();
    let skip = |w: &str| w.is_empty() || w.contains('<') || w.contains('>') || w.contains('$') || w.contains('{') || w.contains('*') || w.starts_with("http") || w.starts_with('#');
    for line in code {
        for seg in line.split(['|', ';']).flat_map(|x| x.split("&&")).flat_map(|x| x.split("||")) {
            let words: Vec<String> = seg.split_whitespace().map(clean).collect();
            if let Some(first) = words.first() {
                if !skip(first) && !first.starts_with('-') && !first.contains('/') && !first.contains('=') && !SHELL_WORDS.contains(&first.as_str()) {
                    add(first.clone());
                    if bins.contains(first) {
                        if let Some(sub) = words.get(1) {
                            if !skip(sub) && !sub.starts_with('-') && !sub.contains('/') && !sub.contains('.') && sub.chars().all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c)) {
                                add(format!("{first} {sub}"));
                            }
                        }
                    }
                }
            }
            for w in &words {
                if skip(w) {
                    continue;
                }
                if w.starts_with('-') && w.len() > 1 && w.chars().any(|c| c.is_ascii_alphabetic()) {
                    add(w.split('=').next().unwrap_or(w).to_string());
                } else if w.contains('/') && !w.starts_with("/tmp") && !w.starts_with("/out") && !w.starts_with("./out") && !w.starts_with('~') && !w.starts_with("/dev/") {
                    add(w.trim_end_matches('/').to_string());
                }
            }
        }
    }
    out
}

/// Checks dry skills against the wet skills they name and the source.
pub struct Grounder {
    /// Wet skill name -> its folder (this run's or the library's).
    pub wet: std::collections::HashMap<String, PathBuf>,
    /// The program's help output.
    pub help: String,
    pub bins: Vec<String>,
    pub cart: PathBuf,
    source: std::sync::OnceLock<String>,
}

impl Grounder {
    pub fn new(wet: std::collections::HashMap<String, PathBuf>, help: String, bins: Vec<String>, cart: PathBuf) -> Self {
        Grounder { wet, help, bins, cart, source: std::sync::OnceLock::new() }
    }

    fn source(&self) -> &str {
        self.source.get_or_init(|| {
            let mut files = vec![];
            source_files(&self.cart, &self.cart, 0, &mut files);
            let mut t = String::new();
            for f in files {
                if t.len() > SOURCE_CAP {
                    break;
                }
                if std::fs::metadata(&f).map(|m| m.len() < 2_000_000).unwrap_or(false) {
                    if let Ok(x) = std::fs::read_to_string(&f) {
                        t.push_str(&f.strip_prefix(&self.cart).unwrap_or(&f).to_string_lossy());
                        t.push('\n');
                        t.push_str(&x);
                        t.push('\n');
                    }
                }
            }
            t
        })
    }

    /// Ok, or why the dry skill is rejected.
    pub fn check(&self, md: &str) -> std::result::Result<Vec<String>, String> {
        self.check_skill(md, None)
    }

    /// `check` for a dry skill in its folder `own`: a path or file name it
    /// shows is grounded too when it is a file bundled in its own folder or
    /// in one of its wet skills' folders (`scripts/run.sh`, `assets/x.py`),
    /// or a file its own code writes (`> run.log`, `tee out.txt`). Only the
    /// folders' file NAMES count: the text of its own files never grounds a
    /// command or flag, so an invented one is still rejected.
    pub fn check_skill(&self, md: &str, own: Option<&Path>) -> std::result::Result<Vec<String>, String> {
        let f = parse_front(md);
        let wet: Vec<String> = meta(&f, "skillbridge-wet").unwrap_or("").split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
        if wet.is_empty() {
            return Err("names no wet skill (skillbridge-wet)".into());
        }
        let mut text = self.help.clone();
        for w in &wet {
            let Some(d) = self.wet.get(w) else { return Err(format!("names wet skill `{w}`, which doesn't exist")) };
            text.push_str(&skill_text(d));
        }
        let mut folders: Vec<(String, PathBuf)> = wet.iter().filter_map(|w| self.wet.get(w).map(|d| (w.clone(), d.clone()))).collect();
        if let Some(o) = own {
            folders.push((o.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), o.to_path_buf()));
        }
        let bundled = bundled_files(&folders);
        let written = own.map(|o| written_names(md, o)).unwrap_or_default();
        let missing: Vec<String> = claims(md, &self.bins).into_iter().filter(|c| {
            let c = c.strip_prefix("/cartridge/").unwrap_or(c);
            !text.contains(c) && !self.source().contains(c) && !own_file(c, &bundled, &written)
        })
        .collect();
        if missing.is_empty() {
            Ok(wet)
        } else {
            Err(format!("not in its wet skills or the source: {}", missing.iter().take(4).map(|m| format!("`{m}`")).collect::<Vec<_>>().join(", ")))
        }
    }
}

/// (folder name, relative path) of every file bundled in these skill folders.
fn bundled_files(folders: &[(String, PathBuf)]) -> Vec<(String, String)> {
    let mut out = vec![];
    for (name, d) in folders {
        let mut files = vec![];
        walk(d, d, 0, &mut files);
        for p in files {
            if let Ok(r) = p.strip_prefix(d) {
                out.push((name.clone(), r.to_string_lossy().replace('\\', "/")));
            }
        }
    }
    out
}

/// Base names of the files a dry skill's own code writes: redirect targets,
/// `tee` arguments and `-o`/`--output` values, in its SKILL.md code blocks
/// and its scripts/.
fn written_names(md: &str, own: &Path) -> Vec<String> {
    let mut code = String::new();
    let mut fence = false;
    for l in md.lines() {
        if l.trim_start().starts_with("```") {
            fence = !fence;
        } else if fence {
            code.push_str(l);
            code.push('\n');
        }
    }
    if let Ok(rd) = std::fs::read_dir(own.join("scripts")) {
        for e in rd.flatten() {
            if let Ok(t) = std::fs::read_to_string(e.path()) {
                code.push_str(&t);
                code.push('\n');
            }
        }
    }
    let mut out: Vec<String> = vec![];
    for line in code.lines() {
        let spaced = line.replace(">>", " > ").replace("&>", " > ").replace("2>", " > ").replace('>', " > ");
        let words: Vec<&str> = spaced.split_whitespace().collect();
        let mut tee = false;
        for (i, w) in words.iter().enumerate() {
            let after_op = i > 0 && (words[i - 1] == ">" || words[i - 1] == "-o" || words[i - 1] == "--output");
            let target = if (tee && !w.starts_with('-')) || after_op {
                Some(*w)
            } else {
                w.strip_prefix("--output=")
            };
            if ["|", ";", "&&", "||"].contains(w) {
                tee = false;
            } else if *w == "tee" {
                tee = true;
            }
            if let Some(t) = target {
                let t = t.trim_matches(|c: char| "\"'`;()".contains(c));
                let base = t.rsplit('/').next().unwrap_or(t);
                if !base.is_empty() && !base.starts_with('&') && !out.iter().any(|x| x == base) {
                    out.push(base.to_string());
                }
            }
        }
    }
    out
}

/// A claimed path or file name that is one of the skill's own bundled files
/// (or its wet skills'), or a file its own code writes.
fn own_file(c: &str, bundled: &[(String, String)], written: &[String]) -> bool {
    let c = c.strip_prefix("./").unwrap_or(c);
    if c.contains('/') {
        return bundled.iter().any(|(n, r)| c == r || c.ends_with(&format!("{n}/{r}")));
    }
    let file_like = c.rsplit_once('.').is_some_and(|(a, e)| !a.is_empty() && (1..=8).contains(&e.len()) && e.chars().all(|x| x.is_ascii_alphanumeric()));
    file_like && (bundled.iter().any(|(_, r)| r.rsplit('/').next() == Some(c)) || written.iter().any(|w| w == c))
}

/// Source files for grounding: the repo, minus installs and SkillBridge's own
/// folders (its shims in .dos/bin stay, they're what's on PATH).
fn source_files(root: &Path, dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 12 || out.len() > 40_000 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let n = e.file_name().to_string_lossy().to_string();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            let rel = p.strip_prefix(root).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_default();
            if [".git", "node_modules", ".venv", "target", "__pycache__", ".dos/home", ".dos/gear", ".dos/skills"].iter().any(|x| rel == *x || n == *x) {
                continue;
            }
            source_files(root, &p, depth + 1, out);
        } else {
            out.push(p);
        }
    }
}

/// Copy a cartridge's library skills (wet and dry, minus failed ones) into
/// the box at `/cartridge/.dos/skills/<name>/`, so P2 can use them in play.
pub fn stage_for_play(root: &Path, slug: &str, cart: &Path) -> usize {
    let lib = root.join(lib_dir()).join(SKILLS);
    let to = cart.join(".dos").join("skills");
    let mut n = 0;
    for k in library(root).into_iter().filter(|k| k.slug == slug && k.status != "fail") {
        if copy_tree(&lib.join(&k.name), &to.join(&k.name)).is_ok() {
            n += 1;
        }
    }
    let fx = cart.join(".dos").join(FIXES);
    for x in fixes(root).into_iter().filter(|x| x.cartridge == slug) {
        let _ = std::fs::create_dir_all(&fx);
        let _ = std::fs::copy(root.join(lib_dir()).join(FIXES).join(&x.file), fx.join(&x.file));
    }
    n
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)?.flatten() {
        let p = e.path();
        let ft = e.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()) {
                continue;
            }
            copy_tree(&p, &to.join(e.file_name()))?;
        } else {
            std::fs::copy(&p, to.join(e.file_name()))?;
        }
    }
    Ok(())
}

/// Copy the cartridge's own SKILL.md folders into /out/skills untouched
/// (apart from the spec assay). Returns their names.
pub fn take_shipped(cart: &Path, out_skills: &Path, slug: &str, veins: &[Vein]) -> Vec<String> {
    let mut names = vec![];
    for v in veins.iter().filter(|v| v.kind == "shipped-skill") {
        let src = cart.join(&v.path);
        let Some(dir) = src.parent() else { continue };
        let dest = out_skills.join(&v.title);
        if dest.exists() {
            continue;
        }
        if copy_tree(dir, &dest).is_err() {
            continue;
        }
        // Shipped skills are written by the authors: mark them so.
        if let Ok(md) = std::fs::read_to_string(dest.join("SKILL.md")) {
            let mut f = parse_front(&md);
            if meta(&f, "skillbridge-verified").is_none() {
                set_meta(&mut f, "skillbridge-verified", "shipped");
            }
            set_meta(&mut f, "skillbridge-vein", &v.path);
            let _ = std::fs::write(dest.join("SKILL.md"), render_front(&f));
        }
        if let Some(n) = assay(&dest, slug, Some(&v.path)) {
            names.push(n);
        }
    }
    names
}

// ------------------------------------------------------------------ library

/// Move the first layout (`.skill-library/<slug>/<skill>/`) to the spec layout.
/// Library sub-folders the REPLAY stages keep their before-copies in
/// (flag stage, shared-flag sweep). Never migrated or removed by `migrate`.
const LIB_WORK_DIRS: &[&str] = &[mastery::BEFORE_DIR, sweep::BEFORE_DIR];

fn migrate(root: &Path) {
    let lib = root.join(lib_dir());
    let Ok(rd) = std::fs::read_dir(&lib) else { return };
    for c in rd.flatten() {
        let n = c.file_name().to_string_lossy().to_string();
        if n == SKILLS || n == REPORTS || n == FIXES || n == package::PACKAGES || n.starts_with('.') || !c.path().is_dir() {
            continue;
        }
        // The REPLAY stages' before-copies are not an old per-cartridge
        // folder: deleting them broke every flag/sweep restore.
        if LIB_WORK_DIRS.contains(&n.as_str()) {
            continue;
        }
        let Ok(sk) = std::fs::read_dir(c.path()) else { continue };
        for s in sk.flatten() {
            if s.path().join("SKILL.md").is_file() {
                if let Some(name) = assay(&s.path(), &n, None) {
                    let from = c.path().join(&name);
                    let to = lib.join(SKILLS).join(&name);
                    let _ = std::fs::create_dir_all(lib.join(SKILLS));
                    if !to.exists() {
                        let _ = std::fs::rename(&from, &to);
                    }
                }
            }
        }
        if c.path().join("REPORT.md").is_file() {
            let _ = std::fs::create_dir_all(lib.join(REPORTS));
            let _ = std::fs::rename(c.path().join("REPORT.md"), lib.join(REPORTS).join(format!("{n}.md")));
        }
        let _ = std::fs::remove_dir_all(c.path());
    }
}

/// Rename legacy `domain-os-*` front-matter keys to `skillbridge-*` in every
/// library skill (hash-neutral: see `legacy`).
fn upgrade_legacy_keys(root: &Path) {
    let Ok(rd) = std::fs::read_dir(root.join(lib_dir()).join(SKILLS)) else { return };
    for s in rd.flatten() {
        super::legacy::upgrade_skill(&s.path());
    }
}

/// Every skill in the library.
pub fn library(root: &Path) -> Vec<MinedSkill> {
    migrate(root);
    repair_escapes(root);
    upgrade_legacy_keys(root);
    record_fixes(root);
    let mut v = vec![];
    let Ok(rd) = std::fs::read_dir(root.join(lib_dir()).join(SKILLS)) else { return v };
    for s in rd.flatten() {
        let Ok(md) = std::fs::read_to_string(s.path().join("SKILL.md")) else { continue };
        let f = parse_front(&md);
        let status = status_of(&f);
        v.push(MinedSkill {
            slug: meta(&f, "skillbridge-cartridge").unwrap_or("").to_string(),
            name: if f.name.is_empty() { s.file_name().to_string_lossy().to_string() } else { f.name.clone() },
            use_when: use_when(&f),
            description: f.description.clone(),
            verified: status == "pass" || status == "shipped",
            vein: meta(&f, "skillbridge-vein").unwrap_or("").to_string(),
            note: meta(&f, "skillbridge-fail").or(meta(&f, "skillbridge-needs")).or(meta(&f, super::safety::QUARANTINE_KEY).filter(|_| status == "quarantined")).unwrap_or("").to_string(),
            kind: kind_of(&f),
            wet: list_meta(&f, "skillbridge-wet"),
            fixes: list_meta(&f, "skillbridge-fixes"),
            run: if status == "pass" { meta(&f, "skillbridge-run").unwrap_or("").to_string() } else { String::new() },
            proved_ms: if status == "pass" { proved_ms(&s.path()) } else { None },
            served: false,
            category: meta(&f, super::skillindex::CATEGORY_KEY).unwrap_or("").to_string(),
            tags: list_meta(&f, super::skillindex::TAGS_KEY),
            rank: None,
            labels: vec![],
            quarantine: if status == "quarantined" { meta(&f, super::safety::QUARANTINE_KEY).map(|q| q.split(" | ").map(str::to_string).collect()).unwrap_or_default() } else { vec![] },
            intents: super::skillindex::intents_in(&s.path(), &f.body),
            status,
        });
    }
    v.sort_by(|a, b| a.slug.cmp(&b.slug).then(a.name.cmp(&b.name)));
    v
}

fn safe(seg: &str) -> Result<&str> {
    if seg.is_empty() || seg.contains('/') || seg.contains('\\') || seg.starts_with('.') {
        return Err(Error::Other("bad name".into()));
    }
    Ok(seg)
}

/// The time SkillBridge's last verify run on a skill wrote its log (epoch
/// ms). Read only; used for a pass, where that run is the proof.
fn proved_ms(dir: &Path) -> Option<u64> {
    let m = std::fs::metadata(dir.join("assets").join("verify.log")).ok()?;
    m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_millis() as u64)
}

/// Most bytes `skill_file` returns from one file.
pub const SKILL_FILE_MAX_BYTES: u64 = 512 * 1024;
/// Most entries `skill_files` lists, and how deep it walks.
const SKILL_FILES_MAX: usize = 2000;
const SKILL_FILES_DEPTH: usize = 8;

/// One file in a skill's folder (`sandbox_skill_files`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SkillFileEntry {
    /// Path relative to the skill folder, `/`-separated.
    pub rel: String,
    pub size: u64,
}

/// One file's text (`sandbox_skill_file`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SkillFileText {
    pub name: String,
    pub rel: String,
    pub size: u64,
    /// At most SKILL_FILE_MAX_BYTES; empty for a binary file.
    pub text: String,
    pub truncated: bool,
    pub binary: bool,
}

/// A library skill's folder, canonical, and checked to sit inside the
/// library's skills folder (the folder itself may not be a symlink).
fn skill_dir_checked(root: &Path, name: &str) -> Result<PathBuf> {
    let skills = root.join(lib_dir()).join(SKILLS);
    let dir = skills.join(safe(name)?);
    let lm = std::fs::symlink_metadata(&dir).map_err(|_| Error::Other(format!("no skill `{name}` in the library")))?;
    if !lm.is_dir() {
        return Err(Error::Other(format!("no skill `{name}` in the library")));
    }
    let canon = dir.canonicalize()?;
    if !canon.starts_with(skills.canonicalize()?) {
        return Err(Error::Other("bad name".into()));
    }
    Ok(canon)
}

/// A relative path inside a skill folder: plain segments only (no `..`,
/// `.`, absolute path, drive prefix, backslash or NUL).
pub fn skill_rel_ok(rel: &str) -> bool {
    use std::path::Component;
    if rel.is_empty() || rel.len() > 512 || rel.contains('\\') || rel.contains('\0') || rel.starts_with('/') {
        return false;
    }
    Path::new(rel).components().all(|c| matches!(c, Component::Normal(_)))
}

/// Every file in a library skill's folder (read only). Symlinks are listed
/// only when they resolve to a file inside the folder; a symlinked folder
/// is never followed.
pub fn skill_files(root: &Path, name: &str) -> Result<Vec<SkillFileEntry>> {
    let dir = skill_dir_checked(root, name)?;
    let mut out = vec![];
    fn walk(base: &Path, d: &Path, depth: usize, out: &mut Vec<SkillFileEntry>) {
        if depth > SKILL_FILES_DEPTH || out.len() >= SKILL_FILES_MAX {
            return;
        }
        let Ok(rd) = std::fs::read_dir(d) else { return };
        let mut es: Vec<_> = rd.flatten().collect();
        es.sort_by_key(|e| e.file_name());
        for e in es {
            if out.len() >= SKILL_FILES_MAX {
                return;
            }
            let p = e.path();
            let Ok(lm) = std::fs::symlink_metadata(&p) else { continue };
            let rel = || p.strip_prefix(base).ok().map(|r| r.to_string_lossy().replace('\\', "/"));
            if lm.is_dir() {
                walk(base, &p, depth + 1, out);
            } else if lm.is_file() {
                if let Some(r) = rel() {
                    out.push(SkillFileEntry { rel: r, size: lm.len() });
                }
            } else if lm.file_type().is_symlink() {
                if let Ok(t) = p.canonicalize() {
                    if t.starts_with(base) && t.is_file() {
                        if let (Some(r), Ok(m)) = (rel(), std::fs::metadata(&t)) {
                            out.push(SkillFileEntry { rel: r, size: m.len() });
                        }
                    }
                }
            }
        }
    }
    walk(&dir, &dir, 0, &mut out);
    Ok(out)
}

/// The text of one file in a library skill's folder (read only, at most
/// SKILL_FILE_MAX_BYTES). Refuses `..`, absolute paths and anything that
/// resolves outside the skill folder (a symlink included).
pub fn skill_file(root: &Path, name: &str, rel: &str) -> Result<SkillFileText> {
    use std::io::Read;
    let dir = skill_dir_checked(root, name)?;
    if !skill_rel_ok(rel) {
        return Err(Error::Other("bad path: use a path inside the skill folder".into()));
    }
    let file = dir.join(rel).canonicalize().map_err(|_| Error::Other(format!("no file `{rel}` in skill `{name}`")))?;
    if !file.starts_with(&dir) {
        return Err(Error::Other("bad path: it leads outside the skill folder".into()));
    }
    let m = std::fs::metadata(&file)?;
    if !m.is_file() {
        return Err(Error::Other(format!("`{rel}` is not a file")));
    }
    let mut buf = vec![];
    std::fs::File::open(&file)?.take(SKILL_FILE_MAX_BYTES).read_to_end(&mut buf)?;
    let binary = buf.iter().take(8192).any(|b| *b == 0);
    Ok(SkillFileText { name: name.to_string(), rel: rel.to_string(), size: m.len(), text: if binary { String::new() } else { String::from_utf8_lossy(&buf).into_owned() }, truncated: m.len() > SKILL_FILE_MAX_BYTES, binary })
}

/// The SKILL.md text for one library skill.
pub fn read_skill(root: &Path, _slug: &str, name: &str) -> Result<String> {
    Ok(std::fs::read_to_string(root.join(lib_dir()).join(SKILLS).join(safe(name)?).join("SKILL.md"))?)
}

/// Save an edited SKILL.md from the Workbench. The skill keeps its folder and
/// cartridge; an edit marks it untested until it's re-tested.
pub fn write_skill(root: &Path, name: &str, md: &str) -> Result<MinedSkill> {
    let dir = root.join(lib_dir()).join(SKILLS).join(safe(name)?);
    if !dir.join("SKILL.md").is_file() {
        return Err(Error::Other(format!("no skill `{name}` in the library")));
    }
    let old = parse_front(&std::fs::read_to_string(dir.join("SKILL.md"))?);
    let mut f = parse_front(md);
    if f.description.trim().is_empty() {
        return Err(Error::Other("a skill needs a description (what it does and when to use it)".into()));
    }
    f.name = name.to_string();
    for k in ["skillbridge-cartridge", "skillbridge-vein", "skillbridge-kind"] {
        if meta(&f, k).is_none() {
            if let Some(v) = meta(&old, k) {
                set_meta(&mut f, k, v);
            }
        }
    }
    if f.body.trim() != old.body.trim() || f.description != old.description {
        // Remember the failure, so a later pass is logged as a fix.
        if let Some(why) = meta(&old, "skillbridge-fail").filter(|w| !w.trim().is_empty()) {
            set_meta(&mut f, "skillbridge-last-fail", why);
            if let Some(at) = meta(&old, "skillbridge-fail-at") {
                set_meta(&mut f, "skillbridge-last-fail-at", at);
            }
        }
        set_meta(&mut f, "skillbridge-verified", "untested");
        del_meta(&mut f, "skillbridge-proof");
        del_meta(&mut f, "skillbridge-fail");
        del_meta(&mut f, "skillbridge-fail-at");
    }
    std::fs::write(dir.join("SKILL.md"), render_front(&f))?;
    library(root).into_iter().find(|s| s.name == name).ok_or_else(|| Error::Other("saved, but the skill didn't read back".into()))
}

/// Delete one skill from the library (Skill Workbench).
pub fn delete_skill(root: &Path, name: &str) -> Result<()> {
    let dir = root.join(lib_dir()).join(SKILLS).join(safe(name)?);
    if !dir.join("SKILL.md").is_file() {
        return Err(Error::Other(format!("no skill `{name}` in the library")));
    }
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

/// A verify script has to run something real. Only reading files, echoing,
/// swallowing failures (`|| true`) or probing the environment (`uname`,
/// `true`, `test -n`, `grep -q .` on such output, see `discrim::WEAK`)
/// proves nothing.
pub fn trivial_script(src: &str) -> bool {
    const FAKE: &[&str] = &[
        "echo", "printf", "true", "exit", ":", "test", "[", "[[", "cat", "ls", "cd", "mkdir", "export", "if", "then", "else", "elif", "fi", "do", "done", "}", ")", "sleep", "rm", "touch", "cp", "grep", "sed", "head", "tail", "wc", "find", "awk", "set", "readonly", "local", "return",
    ];
    let real = src
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter(|l| !(l.contains("|| true") || l.contains("|| exit 0") || l.contains("|| :") || l.contains("; true")))
        .filter(|l| {
            // Any command of the line (pipes, &&, ;, $( ... )) that runs a real program.
            super::discrim::commands(l).iter().any(|c| match super::discrim::program_word(c) {
                // `bash -c '...'`: only its body's commands count (parsed as commands of their own).
                Some((i, w)) if super::discrim::is_shell(&w) && c.iter().skip(i + 1).any(|x| x == "-c") => false,
                Some((_, w)) => !w.is_empty() && !FAKE.contains(&w.as_str()) && !super::discrim::WEAK.contains(&w.as_str()) && w != "command -v",
                None => false,
            })
        })
        .count();
    real == 0
}

/// Words a run.sh may use that are bash itself, not the program.
const BASH_WORDS: &[&str] = &["local", "case", "esac", "shift", "return", "declare", "read", "getopts", "trap", "elif", "until", "break", "continue", "pwd", "realpath", "mktemp", "date", "stat", "printf", "in", "{", "}", "!"];

/// Shell utilities of the box image beyond `SHELL_WORDS`, `BASH_WORDS` and
/// `discrim::WEAK`: their flags are theirs, not the cartridge's.
const BOX_UTILS: &[&str] = &["rmdir", "sleep", "ln", "gzip", "gunzip", "xz", "sync", "kill", "command -v", "install", "nice", "nohup", "timeout"];

/// Interpreters of the box image. Running one is not cartridge surface, and
/// neither are its own short options (`python3 -c`, `-m`, `-u`); a long
/// `--flag` after it (a module's option) still has to be shown.
const BOX_INTERPRETERS: &[&str] = &["python3", "python"];

fn box_util(p: &str) -> bool {
    let p = if p == "command -v" { p } else { p.rsplit('/').next().unwrap_or(p) };
    SHELL_WORDS.contains(&p) || BASH_WORDS.contains(&p) || super::discrim::WEAK.contains(&p) || BOX_UTILS.contains(&p)
}

fn box_interpreter(p: &str) -> bool {
    BOX_INTERPRETERS.contains(&p.rsplit('/').next().unwrap_or(p))
}

/// A path of the box itself rather than of the cartridge's surface: the
/// mounts `/cartridge` and `/out`, scratch (`/tmp`), and the box/recipe's own
/// hidden folders at the cartridge root (`/cartridge/.<dir>/...`, where the
/// box setup installs the program and keeps its recipe).
fn box_path(p: &str) -> bool {
    let p = p.trim_matches(|c| c == '"' || c == '\'');
    let p = p.trim_end_matches('/');
    p == "/cartridge" || p == "/out" || p.starts_with("/out/") || p == "/tmp" || p.starts_with("/tmp/") || p.starts_with("/cartridge/.")
}

/// How a dry skill's run.sh uses each word, so the run.sh-vs-Steps check
/// asks only about the cartridge's own surface: flags that belong to shell
/// utilities (`mkdir -p`, `rm -rf`, `grep -E`, `ls -la`), box paths and
/// variables set to them, and fragments of command substitutions or of a
/// utility's quoted argument are the shell's, not the program's. A flag on
/// any other command (the cartridge's program, or anything unknown) and
/// every documented flag or config key of the cartridge still has to be in
/// the Steps.
struct RunShTokens {
    /// Flags (name before `=`) given to shell utilities / interpreters' short options.
    util_flags: Vec<String>,
    /// Flags given to any other command (the cartridge's program or unknown).
    prog_flags: Vec<String>,
    /// Program words of the script's commands (as written).
    programs: Vec<String>,
    /// Non-flag arguments of shell-utility and interpreter commands (quotes stripped).
    util_args: Vec<String>,
    /// The cartridge's documented flag / config-key names (dash form), may be empty.
    surface: Vec<String>,
}

impl RunShTokens {
    fn new(run: &str, surface: &[String]) -> Self {
        let mut t = RunShTokens { util_flags: vec![], prog_flags: vec![], programs: vec![], util_args: vec![], surface: surface.to_vec() };
        for c in super::discrim::commands(run) {
            let Some((i, p)) = super::discrim::program_word(&c) else { continue };
            let util = box_util(&p);
            let interp = box_interpreter(&p);
            t.programs.push(p.clone());
            // Options before the program word belong to its prefixes (`env -u X`, `timeout -k 5 30`, `nice -n 5`).
            for w in c.iter().take(i).filter(|w| w.starts_with('-') && w.len() > 1) {
                t.util_flags.push(w.split('=').next().unwrap_or(w).to_string());
            }
            for w in c.iter().skip(i + 1) {
                if w.starts_with('-') && w.len() > 1 {
                    let name = w.split('=').next().unwrap_or(w).to_string();
                    if util || (interp && !name.starts_with("--")) {
                        t.util_flags.push(name);
                    } else {
                        t.prog_flags.push(name);
                    }
                } else if util || interp {
                    // A utility's argument, or an interpreter's inline program text (`python3 -c '...'`).
                    t.util_args.push(w.clone());
                }
            }
        }
        t
    }

    /// Dash-form key of a word (`^save_directory` -> `save-directory`).
    fn key(w: &str) -> String {
        w.trim_start_matches('-').trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).to_lowercase().replace('_', "-")
    }

    fn in_surface(&self, w: &str) -> bool {
        let k = Self::key(w);
        k.len() > 1 && self.surface.contains(&k)
    }

    /// The claim `c` (not literally in the Steps) as it should be reported,
    /// or None when it isn't the cartridge's surface or the Steps show it.
    fn unshown(&self, c: &str, body: &str) -> Option<String> {
        // 1. A flag given only to shell utilities (and not a documented flag of the cartridge).
        if c.starts_with('-') {
            let util_only = self.util_flags.iter().any(|f| f == c) && !self.prog_flags.iter().any(|f| f == c);
            return if util_only && !(c.starts_with("--") && self.in_surface(c)) { None } else { Some(c.to_string()) };
        }
        // 2. A shell variable set to a box path (`REPLYKIT=/cartridge/.dos/bin/replykit`).
        if let Some((k, v)) = c.split_once('=') {
            let var = !k.is_empty() && k.chars().next().is_some_and(|x| x.is_ascii_alphabetic() || x == '_') && k.chars().all(|x| x.is_ascii_alphanumeric() || x == '_');
            if var && box_path(v) {
                return None;
            }
        }
        // 3. A box path (`/cartridge`, `/out/...`, `/cartridge/.dos/...`).
        if box_path(c) {
            return None;
        }
        // 4. A command-substitution fragment: `pwd)` from `"$(cd .. && pwd)/x"`.
        if c.contains(')') || c.contains('(') {
            let head = c.split([')', '(']).map(|s| s.trim_matches('/')).find(|s| !s.is_empty()).unwrap_or("");
            let rest_is_path_tail = c.split_once(')').map(|(_, r)| r.trim_matches('/').is_empty()).unwrap_or(true);
            if (head.is_empty() || box_util(head) || box_interpreter(head)) && rest_is_path_tail {
                return None;
            }
        }
        // 5. A shell utility or interpreter used as a program (`readlink`, `python3`).
        if !c.contains('/') && !c.contains('=') && (box_util(c) || box_interpreter(c)) {
            return None;
        }
        // 6. A fragment of a shell utility's argument (sed's `s|^key = .*|...|`
        //    splits on `|`), not a program the script runs. A config key of the
        //    cartridge is still asked for (either spelling counts); with a known
        //    surface, any other fragment is the utility's text.
        if !c.contains('/') && !self.programs.iter().any(|p| p == c) && self.util_args.iter().any(|a| a.contains(c)) {
            let k = Self::key(c);
            if k.is_empty() {
                return None;
            }
            let known = !self.surface.is_empty();
            if known && !self.in_surface(c) {
                return None;
            }
            let shown = body.contains(&k) || body.contains(&k.replace('-', "_"));
            return if shown { None } else { Some(k.replace('-', "_")) };
        }
        Some(c.to_string())
    }
}

/// The rules for a skill's `scripts/run.sh`, the script that does the job:
/// it runs something real, verify.sh proves it by running it, and a dry
/// skill's run.sh uses only commands, flags and paths its own Steps show
/// (its Steps are grounded in the wet skills and the source).
/// Ok(Some(usage)) when there is a run.sh that keeps the rules, Ok(None)
/// when there is none, Err(why) when it breaks one.
pub fn run_check(dir: &Path) -> std::result::Result<Option<String>, String> {
    let Ok(run) = std::fs::read_to_string(dir.join("scripts").join("run.sh")) else { return Ok(None) };
    if trivial_script(&run) {
        return Err("its run.sh runs nothing real (only echo, file reads or `|| true`)".into());
    }
    let verify = std::fs::read_to_string(dir.join("scripts").join("verify.sh")).unwrap_or_default();
    if !super::discrim::runs_run_sh(&verify) {
        return Err("verify.sh doesn't run scripts/run.sh (a comment or a string naming it doesn't count), so the script that does the job isn't proven".into());
    }
    let md = std::fs::read_to_string(dir.join("SKILL.md")).unwrap_or_default();
    let f = parse_front(&md);
    if kind_of(&f) == "dry" {
        // Bash's own tests (`[ $# -ge 1 ]`) and `set -euo pipefail` aren't the program.
        let code: String = run
            .lines()
            .filter(|l| !l.trim_start().starts_with('#') && !l.trim_start().starts_with("set "))
            .map(strip_tests)
            .collect::<Vec<_>>()
            .join("\n")
            .replace("$(", "\n")
            .replace('`', "\n");
        let shell = RunShTokens::new(&run, &super::safety::skill_surface_terms(dir));
        let missing: Vec<String> = claims(&format!("```\n{code}\n```\n"), &[])
            .into_iter()
            .filter(|c| !BASH_WORDS.contains(&c.as_str()))
            .filter(|c| !c.starts_with("scripts/") && !c.ends_with("/run.sh"))
            .filter(|c| !f.body.contains(c.strip_prefix("/cartridge/").unwrap_or(c)))
            .filter_map(|c| shell.unshown(&c, &f.body))
            .fold(vec![], |mut v: Vec<String>, c| {
                if !v.contains(&c) {
                    v.push(c);
                }
                v
            });
        if !missing.is_empty() {
            return Err(format!("run.sh uses what its Steps don't show: {}", missing.iter().take(4).map(|m| format!("`{m}`")).collect::<Vec<_>>().join(", ")));
        }
    }
    let usage = run
        .lines()
        .take(6)
        .find_map(|l| l.trim().strip_prefix('#').map(str::trim).and_then(|l| l.strip_prefix("usage:").or(l.strip_prefix("Usage:"))).map(str::trim))
        .filter(|u| !u.is_empty())
        .map(|u| clip_line(u, 160))
        .unwrap_or_else(|| "scripts/run.sh".into());
    Ok(Some(usage))
}

/// Scripts byproduct: the frozen script's path for a skill, when run.sh's
/// interpreter allows a header.
fn byproduct_path(dir: &Path, name: &str) -> Option<PathBuf> {
    let run = std::fs::read_to_string(dir.join("scripts").join("run.sh")).unwrap_or_default();
    let fname = super::probe::byproduct_name(name, &run).unwrap_or_else(|| format!("{name}.sh"));
    Some(dir.join("scripts").join(fname))
}

/// Before a verify (byproduct on): a file under the byproduct's names with
/// no valid SkillBridge header is removed, unless run.sh / verify.sh use it.
pub fn remove_planted_byproduct(dir: &Path, name: &str) -> Option<String> {
    let scripts = dir.join("scripts");
    let used = format!("{}\n{}", std::fs::read_to_string(scripts.join("run.sh")).unwrap_or_default(), std::fs::read_to_string(scripts.join("verify.sh")).unwrap_or_default());
    let stem = if name == "run" || name == "verify" { format!("{name}-proven") } else { name.to_string() };
    let mut out = None;
    for ext in ["sh", "py"] {
        let f = format!("{stem}.{ext}");
        let p = scripts.join(&f);
        let Ok(t) = std::fs::read_to_string(&p) else { continue };
        if super::probe::byproduct_valid(&t) || used.contains(&f) {
            continue;
        }
        if std::fs::remove_file(&p).is_ok() {
            out = Some(format!("{name}: removed scripts/{f}: it carried no valid SkillBridge proven-script header"));
        }
    }
    out
}

/// After a verify (byproduct on): on pass, freeze the run.sh that verify.sh
/// executed as `scripts/<name>.sh` with a header (withheld on a scrub hit);
/// on anything else, delete a stale one. Never touches status or proof.
pub fn write_byproduct(dir: &Path, name: &str, slug: &str, st: &str, keys: &[String]) -> Option<String> {
    let scripts = dir.join("scripts");
    let run = std::fs::read_to_string(scripts.join("run.sh")).ok();
    let target = byproduct_path(dir, name)?;
    let rel = format!("scripts/{}", target.file_name()?.to_string_lossy());
    let stale = |t: &Path| std::fs::read_to_string(t).is_ok_and(|x| super::probe::byproduct_valid(&x));
    if st != "pass" {
        for ext in ["sh", "py"] {
            let stem = target.file_stem()?.to_string_lossy().to_string();
            let p = scripts.join(format!("{stem}.{ext}"));
            if stale(&p) && std::fs::remove_file(&p).is_ok() {
                return Some(format!("{name}: removed its proven script ({st})"));
            }
        }
        return None;
    }
    let run = run?;
    if super::probe::byproduct_name(name, &run).is_none() {
        return Some(format!("{name}: script withheld: run.sh's interpreter can't carry the header"));
    }
    if let Some(why) = super::probe::withhold_reason(&run, keys) {
        if stale(&target) {
            let _ = std::fs::remove_file(&target);
        }
        return Some(format!("{name}: script withheld: {why}"));
    }
    if target.exists() && !stale(&target) {
        // Its own scripts use a file under this name: leave it.
        return Some(format!("{name}: script withheld: {rel} is the skill's own file"));
    }
    let log = std::fs::read_to_string(dir.join("assets").join("verify.log")).unwrap_or_default();
    let body = super::probe::byproduct(name, slug, &run, &log, &super::probe::iso_utc(crate::cartridge::now_ms()));
    match std::fs::write(&target, body) {
        Ok(_) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755));
            }
            Some(format!("{name}: froze its proven run.sh as {rel}"))
        }
        Err(e) => Some(format!("{name}: couldn't write {rel} ({e}); the verify result stands")),
    }
}

/// A line without its `[ ... ]` / `[[ ... ]]` tests.
fn strip_tests(l: &str) -> String {
    let mut out = l.to_string();
    while let Some(a) = out.find("[ ") {
        let Some(b) = out[a..].find(" ]").map(|b| a + b) else { break };
        let end = if out[b..].starts_with(" ]]") { b + 3 } else { b + 2 };
        let start = if a > 0 && out[..a].ends_with('[') { a - 1 } else { a };
        out.replace_range(start..end, " ");
    }
    out
}

/// Claude ran out of usage (or hit a rate limit): stop and keep progress.
/// A transient rate limit (try again after a wait), not a used-up plan.
pub fn rate_limited(e: &str) -> bool {
    let l = e.to_lowercase();
    let hard = ["usage credits", "usage limit", "out of usage", "quota", "credit balance", "limit reached"].iter().any(|k| l.contains(k));
    !hard && ["rate limit", "rate_limit", " 429", "too many requests", "overloaded", " 529"].iter().any(|k| l.contains(k))
}

fn out_of_credits(e: &str) -> bool {
    let e = e.to_lowercase();
    ["usage credits", "usage limit", "out of usage", "rate limit", "rate_limit", "quota", "credit balance", " 429", "limit reached", "too many requests"].iter().any(|k| e.contains(k))
}

pub(crate) fn clip_line(s: &str, n: usize) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > n {
        one.chars().take(n).collect::<String>() + "..."
    } else {
        one
    }
}

/// Veins of a cartridge mined in earlier runs, so a new run picks up where
/// the last one stopped (credits ran out, stopped, crashed).
/// Resume file: which veins a lens already mined. Wet keeps its old name.
fn veins_file(root: &Path, slug: &str, lens: &str) -> PathBuf {
    let f = if lens == "dry" { format!("{slug}.dry-veins.json") } else { format!("{slug}.veins.json") };
    root.join(lib_dir()).join(REPORTS).join(f)
}

fn load_veins_done(root: &Path, slug: &str, lens: &str) -> Vec<String> {
    std::fs::read_to_string(veins_file(root, slug, lens)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_veins_done(root: &Path, slug: &str, lens: &str, v: &[String]) {
    let p = veins_file(root, slug, lens);
    let _ = std::fs::create_dir_all(p.parent().unwrap_or(root));
    let _ = std::fs::write(p, serde_json::to_string_pretty(v).unwrap_or_default());
}

/// Resume file for v2: veins whose compiled skill passed prove (vein ->
/// skill name), so a resumed run sends them to enrich instead of compiling
/// them again. Sits beside the veins file.
fn compiled_file(root: &Path, slug: &str) -> PathBuf {
    root.join(lib_dir()).join(REPORTS).join(format!("{slug}.compiled.json"))
}

fn load_compiled(root: &Path, slug: &str) -> std::collections::BTreeMap<String, String> {
    std::fs::read_to_string(compiled_file(root, slug)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_compiled(root: &Path, slug: &str, m: &std::collections::BTreeMap<String, String>) {
    let p = compiled_file(root, slug);
    let _ = std::fs::create_dir_all(p.parent().unwrap_or(root));
    let _ = std::fs::write(p, serde_json::to_string_pretty(m).unwrap_or_default());
}

/// P2's vein order in v2: every vein the compiler didn't prove first (in
/// their order), then the proven ones (enrich), in their order.
pub fn p2_order<'a>(rest: &[&'a Vein], enrich: &[String]) -> Vec<&'a Vein> {
    let (mut first, last): (Vec<&Vein>, Vec<&Vein>) = rest.iter().copied().partition(|v| !enrich.contains(&v.path));
    first.extend(last);
    first
}

/// One vein's line in a P2 goal: what the compiler tried on it, or (for a
/// proven compiled vein) the enrich instruction with its skill as the warm
/// start.
fn vein_line(v: &Vein, notes: &std::collections::HashMap<String, String>, enrich: &std::collections::HashMap<String, String>) -> String {
    let base = format!("- [{}] {}{}", v.kind, v.path, if v.title.is_empty() { String::new() } else { format!(" ({})", v.title) });
    if let Some(n) = enrich.get(&v.path) {
        return format!(
            "{base} [ENRICH: SkillBridge's compiler already wrote and proved the skill `{n}` from this vein (skills/{n}/: already written, so don't rewrite, rename or repeat it). Read it as a warm start, then mine every ADDITIONAL skill this vein holds beyond it: other modes, workflows, input formats, outputs and options.]"
        );
    }
    let tried = notes.get(&v.path).map(|n| format!(" [the compiler tried it without a model: {}]", clip_line(n, 300))).unwrap_or_default();
    format!("{base}{tried}")
}

/// How a P2 run on one batch ended.
#[derive(Debug, PartialEq)]
enum BatchEnd {
    Done,
    NoModel,
    OutOfCredits,
    Error,
    /// v2: Claude hit its usage wall; parked until this unix time.
    Parked(u64),
    /// Tools mode: the agent session or its SkillBridge tool server failed.
    /// The run stops (like a user stop); the batch's unfinished veins stay
    /// queued and the error is in the status (`last_error`).
    ToolsFailed,
}

#[derive(Debug, Clone, Serialize)]
pub struct FinishReport {
    pub slug: String,
    pub skills: Vec<String>,
    pub library_dir: String,
}

/// Assay /out/skills, copy it into the library, label the cartridge Finished
/// and eject (keeping /out in its saves).
pub async fn finish(sandbox: &SandboxManager, manager: &WorkspaceManager, id: &str) -> Result<FinishReport> {
    let session = sandbox.list().await.into_iter().find(|s| s.id == id).ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))?;
    let out = sandbox.out_dir(id).await.ok_or_else(|| Error::Other("no /out".into()))?;
    let skills_dir = out.join("skills");
    let lib = manager.root().join(lib_dir());
    migrate(manager.root());
    let mut names = vec![];
    if let Ok(rd) = std::fs::read_dir(&skills_dir) {
        let dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.join("SKILL.md").is_file()).collect();
        for d in dirs {
            if d.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                continue;
            }
            let Some(n) = assay(&d, &session.slug, None) else { continue };
            let src = skills_dir.join(&n);
            // Same name from another cartridge: keep both, the newcomer prefixed.
            let mut dest_name = n.clone();
            if let Ok(md) = std::fs::read_to_string(lib.join(SKILLS).join(&n).join("SKILL.md")) {
                if meta(&parse_front(&md), "skillbridge-cartridge") != Some(session.slug.as_str()) {
                    dest_name = spec_name(&format!("{}-{}", session.slug, n));
                }
            }
            let dest = lib.join(SKILLS).join(&dest_name);
            let _ = std::fs::remove_dir_all(&dest);
            copy_tree(&src, &dest)?;
            if dest_name != n {
                if let Ok(md) = std::fs::read_to_string(dest.join("SKILL.md")) {
                    let mut f = parse_front(&md);
                    f.name = dest_name.clone();
                    std::fs::write(dest.join("SKILL.md"), render_front(&f))?;
                }
            }
            names.push(dest_name);
        }
    }
    names.sort();
    let report = std::fs::read_to_string(skills_dir.join("REPORT.md")).unwrap_or_default();
    let verdict = report.lines().find(|l| l.to_lowercase().contains("verdict")).map(|l| l.trim().trim_start_matches(['#', '-', '*', ' ']).to_string()).unwrap_or_default();
    if !report.is_empty() {
        std::fs::create_dir_all(lib.join(REPORTS))?;
        std::fs::write(lib.join(REPORTS).join(format!("{}.md", session.slug)), &report)?;
    }
    let ws = manager.load(&session.slug)?;
    std::fs::create_dir_all(ws.state_dir())?;
    // A REPLAY (shadow library) never labels the real cartridge Finished.
    let info = FinishedInfo { finished_at_ms: crate::cartridge::now_ms(), skills: names.clone(), verdict };
    if !in_bench() {
        std::fs::write(ws.state_dir().join("finished.json"), serde_json::to_string_pretty(&info)?)?;
    }
    sandbox.eject(id, true, "finished").await?;
    // INDEX time: mining is over for this cartridge.
    super::skillindex::write(manager.root());
    Ok(FinishReport { slug: session.slug, skills: names, library_dir: lib.join(SKILLS).display().to_string() })
}

// ------------------------------------------------------------------ the operation

#[derive(Debug, Clone, Serialize, Default)]
pub struct MinerStatus {
    pub running: bool,
    pub queue: Vec<String>,
    pub current: Option<String>,
    /// The live box being mined, so the player can watch it (the first
    /// one of a parallel batch).
    pub session_id: Option<String>,
    /// Every box the current job runs (a parallel batch has several).
    pub session_ids: Vec<String>,
    /// How many boxes the current batch runs in.
    pub workers: usize,
    /// prospecting | mining | mining-dry | proving | assaying | finishing
    pub phase: String,
    /// wet | dry: which lens the mining phase is on.
    pub lens: String,
    pub step: usize,
    pub veins_total: usize,
    pub veins_done: usize,
    pub skills_found: usize,
    pub done: Vec<MinerResult>,
    pub log: Vec<String>,
    /// Why the last run stopped on an error (tools mode only: the agent
    /// session or its tool server failed). Cleared when the next run starts.
    /// Absent from the JSON when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<MinerError>,
}

/// An error that stopped a Miner run (shown on the Workbench miner card).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MinerError {
    /// `tools_failed`.
    pub kind: String,
    /// start_failed | mcp_refused | session_crashed | timeout
    pub cause: String,
    pub message: String,
    pub slug: String,
    /// `<slug>/<lens>/<batch number>`, e.g. `rea/wet/3`.
    pub batch: String,
    pub at_ms: u64,
}

/// Why an agent-tools session counts as failed (fail loud: no fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolsFail {
    /// Tools can't start here: no loopback server, not a container, Claude
    /// Code missing, signed out, too old, or the process didn't start.
    StartFailed,
    /// The SkillBridge tool server didn't connect (MCP refused, token refused).
    McpRefused,
    /// The session died, ended without a result, errored, or the box stopped answering.
    SessionCrashed,
    /// The session hit its time cap before any vein had a result.
    Timeout,
}

impl ToolsFail {
    pub fn as_str(&self) -> &'static str {
        match self {
            ToolsFail::StartFailed => "start_failed",
            ToolsFail::McpRefused => "mcp_refused",
            ToolsFail::SessionCrashed => "session_crashed",
            ToolsFail::Timeout => "timeout",
        }
    }
    fn label(&self) -> &'static str {
        match self {
            ToolsFail::StartFailed => "the agent session couldn't start",
            ToolsFail::McpRefused => "the SkillBridge tool server was refused",
            ToolsFail::SessionCrashed => "the agent session crashed",
            ToolsFail::Timeout => "the agent session timed out before any vein had a result",
        }
    }
}

/// How one tools session ended, before usage walls and rate limits are told apart.
#[derive(Debug, Clone, PartialEq)]
enum SessionVerdict {
    Stopped,
    Success,
    /// Turn or time cap with some veins finished: one more session for the rest.
    Partial,
    Fail(ToolsFail, String),
    /// A Claude error to classify (usage wall, rate limit, out of credits, or a crash).
    Errored(String),
}

/// Reads one tools session's end. `finished_now`: veins a skill written in
/// this session names.
fn session_verdict(end: &super::claude_code::SessionEnd, dead: bool, finished_now: usize) -> SessionVerdict {
    let text = if end.text.is_empty() { end.subtype.clone() } else { end.text.clone() };
    let low = text.to_lowercase();
    match end.subtype.as_str() {
        "stopped" => SessionVerdict::Stopped,
        "tools_unavailable" if low.contains("unknown option") || low.contains("unknown argument") || low.contains("error: option") => SessionVerdict::Fail(ToolsFail::StartFailed, text),
        "tools_unavailable" => SessionVerdict::Fail(ToolsFail::McpRefused, text),
        _ if dead => SessionVerdict::Fail(ToolsFail::SessionCrashed, format!("the box stopped answering during the agent session ({})", clip_line(&text, 160))),
        "success" if !end.is_error => SessionVerdict::Success,
        "timeout" if finished_now == 0 => SessionVerdict::Fail(ToolsFail::Timeout, text),
        "error_max_turns" | "timeout" => SessionVerdict::Partial,
        "error_during_execution" if low.contains("didn't start") || low.contains("could not make the session folder") || low == "no stdout" => SessionVerdict::Fail(ToolsFail::StartFailed, text),
        "no_result" => SessionVerdict::Fail(ToolsFail::SessionCrashed, text),
        _ => SessionVerdict::Errored(text),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MinerResult {
    pub slug: String,
    pub skills: usize,
    pub ok: bool,
    pub note: String,
}

/// The one Skill Miner for this SkillBridge.
pub static MINER: std::sync::LazyLock<Arc<Miner>> = std::sync::LazyLock::new(|| Arc::new(Miner::default()));


/// `Miner::backend_plan`: set this job's model backend, or keep the one the
/// job it runs inside set.
#[derive(Debug, Clone, PartialEq)]
enum BackendPlan {
    Set(Option<super::openrouter::OrCfg>),
    Inherit,
}

/// One running `mine_one` (nesting depth); `outer` for the outermost.
struct JobDepth<'a> {
    depth: &'a AtomicUsize,
    outer: bool,
}

impl<'a> JobDepth<'a> {
    fn enter(depth: &'a AtomicUsize) -> JobDepth<'a> {
        let outer = depth.fetch_add(1, Ordering::SeqCst) == 0;
        JobDepth { depth, outer }
    }
}

impl Drop for JobDepth<'_> {
    fn drop(&mut self) {
        self.depth.fetch_sub(1, Ordering::SeqCst);
    }
}
#[derive(Default)]
pub struct Miner {
    status: Mutex<MinerStatus>,
    stop: AtomicBool,
    /// Extra P2 guidance for the re-tests of the current batch (REPLAY's
    /// gear and fix stages); empty otherwise.
    hint: std::sync::Mutex<String>,
    /// REPLAY only: most P2 steps one mining run gives the wet lens (0: no
    /// cap), so every run also reaches DERIVE DRY and PROVE.
    wet_cap: AtomicUsize,
    /// Miner v2 on for this job: the compiler, per-task routing, breakers
    /// that park at a usage wall, dry before the wall clears.
    v2: AtomicBool,
    /// v2: compile CLI command veins only; no model at all.
    compile_only: AtomicBool,
    /// v2: when Claude parks at its usage wall, wait for the reset and
    /// carry on in the same job (else stop as v1 does).
    wait_reset: AtomicBool,
    /// v2: a dry pass that must use the Strong tier (escalation).
    force_strong: AtomicBool,
    /// v2: what the compiler tried on veins it handed to P2.
    compile_notes: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// v2: veins whose compiled skill passed prove (vein -> skill name).
    /// They still go to P2, after every other vein, to enrich: mine the
    /// skills the vein holds beyond the compiled one.
    compile_enrich: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// SKILLBRIDGE_P2_LEAN for this job (REPLAY `lean`; the env var also turns it on).
    lean: AtomicBool,
    /// SKILLBRIDGE_P2_TOOLS for this job (REPLAY `tools`; the env var also turns it on).
    tools: AtomicBool,
    /// A/B measurement: read Claude Code's usage block and log it.
    measure: AtomicBool,
    /// REPLAY only: most wet batches one mining run does (0: no cap).
    wet_batches: AtomicUsize,
    claude_version: std::sync::Mutex<Option<String>>,
    /// True while a wet-lens batch runs (the A/B counts only wet mining).
    in_wet: AtomicBool,
    ab: std::sync::Mutex<AbStats>,
    /// REPLAY gap loop only: the targeted veins the next mining run mines
    /// instead of the prospected ones (None: the normal queue).
    gap_targets: std::sync::Mutex<Option<gaploop::GapTargets>>,
    /// REPLAY gap loop only: the surface scan also reads one level down.
    nested_scan: AtomicBool,
    /// True while a REPLAY job (shadow library) runs: requests outside the
    /// job (the Workbench's coverage view) then write nothing to the real library.
    shadow_job: AtomicBool,
    /// REPLAY probe stage only: the surface scan also runs the probes.
    probe_on: AtomicBool,
    /// REPLAY `proven_scripts` only: a passing verify freezes its run.sh.
    proven_scripts: AtomicBool,
    /// REPLAY gap loop only: the gap veins whose batch finished in the
    /// current targeted mining run (Some only while one runs).
    gap_ran: std::sync::Mutex<Option<std::collections::BTreeSet<String>>>,
    /// REPLAY `gap_lean_prompt` only (a targeted run): the goal names only
    /// the library skills for the batch's veins, and a new skill that takes a
    /// library skill's name is renamed.
    gap_lean: AtomicBool,
    /// REPLAY `bad_reply_nudge` only: a P2 reply that isn't one JSON object
    /// gets one note to answer again instead of ending the batch.
    bad_reply_nudge: AtomicBool,
    /// REPLAY `gap_batch` only (a targeted run): veins per wet batch (0: BATCH).
    gap_batch: AtomicUsize,
    /// REPLAY `intent_loop` only (a targeted run): each wet vein is one intent
    /// with its own short agent session, judged and replanned in code.
    intent_on: AtomicBool,
    /// REPLAY `intent_loop`: the current targeted run's intents and results.
    intents: std::sync::Mutex<Option<intent::IntentRun>>,
    /// REPLAY `intent_loop`: the run budget (one REPLAY invocation).
    intent_ledger: std::sync::Mutex<Option<super::spendcap::SpendBook>>,
    /// The OpenRouter backend a MINE start asked for (None: Claude).
    or_start: std::sync::Mutex<Option<super::openrouter::OrCfg>>,
    /// How many `mine_one` calls are running (a REPLAY runs its mining and
    /// coverage jobs inside its own): only the outermost sets the backend.
    job_depth: AtomicUsize,
    /// Tests: a stand-in for the Claude Code session (no claude, no podman).
    #[cfg(test)]
    test_hooks: std::sync::Mutex<Option<Arc<TestHooks>>>,
    /// Verifies not run again because the skill and the cartridge pin were
    /// unchanged since its last passing verify (this process).
    pub(super) proof_skips: AtomicUsize,
    /// The current verify batch's host-service relay mounts (see `hostsvc`).
    host_mounts: std::sync::Mutex<Vec<(PathBuf, String)>>,
    /// Tests: how many times the one-step path (`p2_batch`) ran.
    #[cfg(test)]
    p2_batch_calls: AtomicUsize,
}

/// What a test's stand-in session gets.
#[cfg(test)]
pub(crate) struct TestSession {
    pub token: String,
    /// The goal prompt the session got.
    pub prompt: String,
    pub out_skills: PathBuf,
    pub todo: Vec<String>,
    pub n: usize,
}

#[cfg(test)]
type TestRun = Box<dyn Fn(TestSession) -> std::pin::Pin<Box<dyn Future<Output = super::claude_code::SessionEnd> + Send>> + Send + Sync>;

/// Tests: replaces `tools_ready` and `run_session`.
#[cfg(test)]
pub(crate) struct TestHooks {
    /// Per batch: Err(why) is a start failure.
    pub ready: Box<dyn Fn() -> std::result::Result<(), String> + Send + Sync>,
    pub run: TestRun,
}

/// One mining run's measurement for the A/B (lean / tools / measure runs).
#[derive(Debug, Clone, Default, Serialize)]
pub struct AbStats {
    /// Model calls (v1 / lean) or tool calls (tools) in wet batches.
    pub steps: usize,
    /// `claude` processes started for wet batches.
    pub claude_processes: usize,
    /// Model turns Claude Code reported.
    pub turns: u64,
    pub usage: super::claude_code::Usage,
    pub wet_batches: usize,
    pub veins: usize,
    /// New skills written by wet batches.
    pub skills_new: usize,
    /// Wall-clock time in wet batches (ms).
    pub ms: u64,
    pub sessions: usize,
    /// Tools batches that failed and stopped the run (fail loud; there is no fallback).
    pub tools_failed: usize,
}

fn env_flag(k: &str) -> bool {
    std::env::var(k).map(|v| v.trim() == "1").unwrap_or(false)
}

/// Most tool calls (and model turns) one tools session may make.
const TOOLS_MAX_TURNS: usize = 60;
/// Wall-clock cap of one tools session (one batch).
const TOOLS_BATCH_SECS: u64 = 1500;

/// Most times one v2 job waits out Claude's usage wall.
const MAX_PARKS: usize = 4;
/// Longest one wait for a reset (a reset time further out is distrusted).
const MAX_PARK_SECS: u64 = 6 * 3600;

enum Job {
    Slug(String),
    Session(String),
    /// Re-test library skills of one cartridge, all in one box of it. The
    /// flag: let P2 follow each skill first (else SkillBridge only runs the
    /// verify scripts).
    /// Then: how many boxes (None: as many as fit), and the shadow library
    /// (`.skill-library-<name>`) the skills are in (None: the real one).
    Retest(String, Vec<String>, bool, Option<usize>, Option<String>),
    /// Prove every unproven library skill of a cartridge in one box.
    /// The flag: may P2 write scripts for skills that have none (else
    /// SkillBridge only grounds and runs what's there).
    Prove(String, bool, Option<usize>),
    /// REPLAY: mine a cartridge from zero into a shadow library and run the
    /// mastery stages there (gap scan, gear check, flag coverage, fix,
    /// re-prove) until a pass gains too little. Never touches the real one.
    Replay(String, ReplayOpts),
    /// Record the program's surface and score its coverage (no model).
    Coverage(String),
}

impl Miner {
    /// Miner v2 switches for the job about to run (REPLAY sets them per run;
    /// everything else runs v1).
    pub(crate) fn set_v2(&self, v2: bool, compile_only: bool, wait_reset: bool) {
        self.v2.store(v2, Ordering::SeqCst);
        self.compile_only.store(v2 && compile_only, Ordering::SeqCst);
        self.wait_reset.store(v2 && wait_reset, Ordering::SeqCst);
        self.force_strong.store(false, Ordering::SeqCst);
        if let Ok(mut m) = self.compile_notes.lock() {
            m.clear();
        }
        if let Ok(mut m) = self.compile_enrich.lock() {
            m.clear();
        }
    }

    /// Lean prompt, agent tools and A/B measurement for the job about to
    /// run (REPLAY sets them per run; all off is the v1 behaviour).
    pub(crate) fn set_modes(&self, lean: bool, tools: bool, measure: bool, wet_batches: usize) {
        self.lean.store(lean, Ordering::SeqCst);
        self.tools.store(tools, Ordering::SeqCst);
        self.measure.store(measure, Ordering::SeqCst);
        self.wet_batches.store(wet_batches, Ordering::SeqCst);
        if let Ok(mut v) = self.claude_version.lock() {
            *v = None;
        }
        if let Ok(mut a) = self.ab.lock() {
            *a = AbStats::default();
        }
        super::taskroute::set_measure(self.mode_label().as_deref());
    }

    fn lean_on(&self) -> bool {
        self.lean.load(Ordering::SeqCst) || env_flag("SKILLBRIDGE_P2_LEAN")
    }

    fn tools_wanted(&self) -> bool {
        self.tools.load(Ordering::SeqCst) || env_flag("SKILLBRIDGE_P2_TOOLS")
    }

    fn tools_on(&self) -> bool {
        self.tools_wanted()
    }

    fn measure_on(&self) -> bool {
        self.measure.load(Ordering::SeqCst) || self.lean_on() || self.tools_wanted()
    }

    /// The call log's mode label, None when every new mode is off.
    fn mode_label(&self) -> Option<String> {
        match (self.tools_wanted(), self.lean_on()) {
            (true, true) => Some("tools+lean".into()),
            (true, false) => Some("tools".into()),
            (false, true) => Some("lean".into()),
            (false, false) => self.measure.load(Ordering::SeqCst).then(|| "measure".into()),
        }
    }

    /// This run's A/B numbers so far.
    pub fn ab_stats(&self) -> AbStats {
        self.ab.lock().map(|a| a.clone()).unwrap_or_default()
    }

    /// OpenRouter backend only: model calls from here on count for this label.
    fn or_label(&self, label: &str) {
        if let Some(r) = super::openrouter::active() {
            r.set_vein(label);
        }
    }

    /// OpenRouter backend only: one log line with the label's tokens and $.
    async fn or_log(&self, slug: &str, label: &str) {
        if let Some(line) = super::openrouter::active().and_then(|r| r.vein_line(label)) {
            self.log(format!("{slug} · {line}")).await;
        }
    }

    fn ab_add(&self, f: impl FnOnce(&mut AbStats)) {
        if self.in_wet.load(Ordering::SeqCst) && self.measure_on() {
            if let Ok(mut a) = self.ab.lock() {
                f(&mut a);
            }
        }
    }

    pub async fn status(&self) -> MinerStatus {
        self.status.lock().await.clone()
    }

    /// True while a REPLAY job (shadow library) runs.
    pub fn shadow_job_live(&self) -> bool {
        self.shadow_job.load(Ordering::SeqCst)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    async fn log(&self, line: String) {
        let line = super::openrouter::word_wall_line(line);
        eprintln!("miner: {line}");
        let mut s = self.status.lock().await;
        s.log.push(line);
        let n = s.log.len();
        if n > 300 {
            s.log.drain(..n - 300);
        }
    }

    async fn begin(&self, queue: Vec<String>) -> Result<()> {
        let mut s = self.status.lock().await;
        if s.running {
            return Err(Error::Other("the Skill Miner is already running".into()));
        }
        *s = MinerStatus { running: true, queue, ..Default::default() };
        self.stop.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Queue several cartridges (each boots its own box).
    pub async fn start(self: &Arc<Self>, sandbox: Arc<SandboxManager>, manager: WorkspaceManager, kernel: Arc<Kernel>, slugs: Vec<String>, cap: usize) -> Result<MinerStatus> {
        self.start_with(sandbox, manager, kernel, slugs, cap, None).await
    }

    /// `start` with this run's model backend (None: Claude, as before).
    pub async fn start_with(self: &Arc<Self>, sandbox: Arc<SandboxManager>, manager: WorkspaceManager, kernel: Arc<Kernel>, slugs: Vec<String>, cap: usize, backend: Option<super::openrouter::OrCfg>) -> Result<MinerStatus> {
        let cap = cap.clamp(1, 20);
        let jobs: Vec<String> = slugs.into_iter().take(cap).collect();
        if backend.is_some() {
            super::openrouter::read_key().map_err(Error::Other)?;
        }
        self.begin(jobs.clone()).await?;
        if let Ok(mut b) = self.or_start.lock() {
            *b = backend;
        }
        self.spawn(sandbox, manager, kernel, jobs.into_iter().map(Job::Slug).collect());
        Ok(self.status().await)
    }

    /// Re-test one library skill (Skill Workbench).
    pub async fn retest(self: &Arc<Self>, sandbox: Arc<SandboxManager>, manager: WorkspaceManager, kernel: Arc<Kernel>, name: String) -> Result<MinerStatus> {
        self.retest_many(sandbox, manager, kernel, vec![name], true, None, None).await
    }

    /// Re-test several library skills, grouped by cartridge. Each group is
    /// one batch: its skills split across one or more boxes of that
    /// cartridge (`workers`; None: as many as the host has room for), each
    /// box re-testing skill after skill and ejected once at the end.
    /// Cartridges go one after another.
    /// `lib`: re-test skills of that shadow library instead of the real one
    /// (reads and writes stay in the shadow, as in a REPLAY).
    #[allow(clippy::too_many_arguments)]
    pub async fn retest_many(self: &Arc<Self>, sandbox: Arc<SandboxManager>, manager: WorkspaceManager, kernel: Arc<Kernel>, names: Vec<String>, p2: bool, workers: Option<usize>, lib: Option<String>) -> Result<MinerStatus> {
        if lib.as_ref().is_some_and(|l| !valid_bench_name(l)) {
            return Err(Error::Other("the shadow library must be named .skill-library-<a-z0-9->".into()));
        }
        let mut by_cart: Vec<(String, Vec<String>)> = vec![];
        for name in names {
            let md = match &lib {
                Some(l) => with_lib(l, || read_skill(manager.root(), "", &name))?,
                None => read_skill(manager.root(), "", &name)?,
            };
            let slug = meta(&parse_front(&md), "skillbridge-cartridge").unwrap_or("").to_string();
            if slug.is_empty() || manager.load(&slug).is_err() {
                return Err(Error::Other(format!("`{name}` has no cartridge in the console to test it in")));
            }
            group_by_cartridge(&mut by_cart, slug, name);
        }
        if by_cart.is_empty() {
            return Err(Error::Other("no skills to re-test".into()));
        }
        self.begin(by_cart.iter().map(|(s, _)| s.clone()).collect()).await?;
        self.spawn(sandbox, manager, kernel, by_cart.into_iter().map(|(slug, names)| Job::Retest(slug, names, p2, workers, lib.clone())).collect());
        Ok(self.status().await)
    }

    /// Prove every unproven skill of one cartridge (Skill Workbench).
    pub async fn prove(self: &Arc<Self>, sandbox: Arc<SandboxManager>, manager: WorkspaceManager, kernel: Arc<Kernel>, slug: String, p2: bool, workers: Option<usize>) -> Result<MinerStatus> {
        if manager.load(&slug).is_err() {
            return Err(Error::Other(format!("no cartridge `{slug}` in the console")));
        }
        self.begin(vec![slug.clone()]).await?;
        self.spawn(sandbox, manager, kernel, vec![Job::Prove(slug, p2, workers)]);
        Ok(self.status().await)
    }

    /// Scan one cartridge's surface in a fresh box and score its coverage.
    pub async fn coverage(self: &Arc<Self>, sandbox: Arc<SandboxManager>, manager: WorkspaceManager, kernel: Arc<Kernel>, slug: String) -> Result<MinerStatus> {
        if manager.load(&slug).is_err() {
            return Err(Error::Other(format!("no cartridge `{slug}` in the console")));
        }
        self.begin(vec![slug.clone()]).await?;
        self.spawn(sandbox, manager, kernel, vec![Job::Coverage(slug)]);
        Ok(self.status().await)
    }

    /// REPLAY: mine one cartridge from zero into a shadow library and run
    /// the mastery passes there. The real library is never touched.
    pub async fn replay_start(self: &Arc<Self>, sandbox: Arc<SandboxManager>, manager: WorkspaceManager, kernel: Arc<Kernel>, slug: String, o: ReplayOpts) -> Result<MinerStatus> {
        if manager.load(&slug).is_err() {
            return Err(Error::Other(format!("no cartridge `{slug}` in the console")));
        }
        if !valid_bench_name(&o.lib) {
            return Err(Error::Other("the shadow library must be named .skill-library-<a-z0-9->".into()));
        }
        if o.openrouter.is_some() {
            super::openrouter::read_key().map_err(Error::Other)?;
        }
        self.begin(vec![slug.clone()]).await?;
        self.spawn(sandbox, manager, kernel, vec![Job::Replay(slug, o)]);
        Ok(self.status().await)
    }

    /// FLAG VEINS for this scan (see `group_flags`), logged.
    async fn flag_groups(&self, kernel: &Arc<Kernel>, slug: &str, root: &Path, help: &str) -> Vec<super::coverage::FlagGroup> {
        if super::coverage::flag_cmds(help).is_empty() {
            return vec![];
        }
        let prior = super::coverage::load_surface(root, slug).map(|s| s.flag_groups).unwrap_or_default();
        let (g, lines) = group_flags(help, &prior, |p| async move { flag_group_ask(kernel, slug, &p).await }).await;
        for l in lines {
            self.log(format!("{slug}: {l}")).await;
        }
        g
    }

    /// Record the surface: the top-level scan, each listed command's own
    /// help, and the prospected files. Saved for the coverage score.
    #[allow(clippy::too_many_arguments)]
    async fn scan_surface(&self, sandbox: &SandboxManager, id: &str, cart: &Path, slug: &str, root: &Path, help: &str, flag_groups: Vec<super::coverage::FlagGroup>) -> super::coverage::Surface {
        use super::coverage as cov;
        let cmds = cov::listed_commands(help);
        let mut command_help = vec![];
        for (i, chunk) in cmds.chunks(cov::CMD_SCAN_CHUNK).enumerate() {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            self.status.lock().await.veins_done = i * cov::CMD_SCAN_CHUNK;
            let out = sandbox.exec(id, &cov::command_help_script(chunk)).await.map(|r| r.output).unwrap_or_default();
            command_help.extend(cov::parse_command_help(&out));
        }
        // Gap loop only: one more level for commands whose help lists subcommands.
        if self.nested_scan.load(Ordering::SeqCst) && !self.stop.load(Ordering::SeqCst) {
            let nested = cov::nested_commands(&command_help, cov::MAX_CMD_SCAN);
            let mut got = vec![];
            for chunk in nested.chunks(cov::CMD_SCAN_CHUNK) {
                if self.stop.load(Ordering::SeqCst) {
                    break;
                }
                let out = sandbox.exec(id, &cov::command_help_script(chunk)).await.map(|r| r.output).unwrap_or_default();
                got.extend(cov::parse_command_help(&out));
            }
            let kept = cov::keep_nested(&command_help, got);
            self.log(format!("{slug}: nested scan: {} subcommand(s) listed, {} read", nested.len(), kept.len())).await;
            command_help.extend(kept);
        }
        // Probe stage only: the probes, in this same throwaway box.
        let probe = if self.probe_on.load(Ordering::SeqCst) && !self.stop.load(Ordering::SeqCst) { Some(self.run_probes(sandbox, id, slug, help).await) } else { None };
        let s = cov::Surface { slug: slug.into(), scanned_ms: crate::cartridge::now_ms(), help: help.into(), command_help, veins: prospect(cart), probe, flag_groups };
        let _ = cov::save_surface(root, &s);
        s
    }

    /// The probe stage (spec v4) in a scan box: the static gather (grep and
    /// find, nothing of the cartridge runs), Go main packages built into
    /// /tmp/probe when they aren't on PATH, help for those and for scripts
    /// that handle help, then servers started on 127.0.0.1 with GET on their
    /// public routes and MCP servers asked `tools/list`. No model; nothing
    /// is written to the library, /cartridge or /out.
    async fn run_probes(&self, sandbox: &SandboxManager, id: &str, slug: &str, help: &str) -> super::probe::ProbeBlock {
        use super::probe as pr;
        let t0 = std::time::Instant::now();
        self.phase("probing").await;
        let image = sandbox.get(id).await.map(|s| s.spec.image.clone()).unwrap_or_default();
        let mut block = pr::ProbeBlock { ran_ms: crate::cartridge::now_ms(), box_image: image, ..Default::default() };
        let chunks = match sandbox.exec_for(id, &pr::gather_script(), 280).await {
            Ok(r) if !r.timed_out => r.output.lines().filter(|l| l.starts_with("chunk.")).map(String::from).collect::<Vec<_>>(),
            Ok(_) => {
                self.log(format!("{slug}: probe: the static gather timed out")).await;
                vec![]
            }
            Err(e) => {
                self.log(format!("{slug}: probe: the static gather failed ({e})")).await;
                vec![]
            }
        };
        let mut text = String::new();
        for c in chunks.iter().take(60) {
            if let Ok(r) = sandbox.exec(id, &pr::read_chunk_script(c)).await {
                text.push_str(&r.output);
                if !r.output.ends_with('\n') {
                    text.push('\n');
                }
            }
        }
        let g = pr::parse_gather(&text);
        let (mut b, e, mut stats) = pr::build_static(&g, help);
        let static_ms = t0.elapsed().as_millis() as u64;
        for k in ["P1", "P3", "P4", "P5", "P6", "P8", "P9"] {
            if let Some(st) = stats.get_mut(k) {
                st.ms = static_ms;
                st.ok = !chunks.is_empty();
            }
        }
        // P2c: build Go entry points that aren't on PATH, then a help crawl.
        let t2 = std::time::Instant::now();
        let mut built: Vec<String> = vec![];
        if let Some(sh) = pr::go_build_script(&e.go_mains) {
            if !self.stop.load(Ordering::SeqCst) {
                if let Ok(r) = sandbox.exec_for(id, &sh, 320).await {
                    built = r.output.lines().filter_map(|l| l.strip_prefix("@@BUILT ")).map(|x| x.trim().to_string()).collect();
                }
            }
        }
        let scripts = pr::helpable_scripts(&e);
        if (!built.is_empty() || !scripts.is_empty()) && !self.stop.load(Ordering::SeqCst) {
            if let Ok(r) = sandbox.exec(id, &pr::help_script(&built, &scripts)).await {
                let helps = pr::parse_sections_at(&r.output, "@@HELP ");
                let n = pr::add_help(&mut b, &helps);
                if let Some(st) = stats.get_mut("P2") {
                    st.items += n;
                }
            }
        }
        if let Some(st) = stats.get_mut("P2") {
            st.ms = static_ms + t2.elapsed().as_millis() as u64;
            st.ok = !chunks.is_empty();
            st.note = format!("{} Go bin(s) built into /tmp/probe/bin, {} help run(s)", built.len(), built.len() + scripts.len());
        }
        // P7: run-and-observe (loopback only, GET on public routes only).
        let t7 = std::time::Instant::now();
        let public_get: Vec<String> = b.items.iter().filter(|i| i.kind == "endpoint" && i.public && i.id.starts_with("GET ")).map(|i| i.id[4..].to_string()).collect();
        let mut observed = 0usize;
        let mut any_up = false;
        let mut first_fail: Option<(String, String)> = None;
        let bins: Vec<String> = b.items.iter().filter(|i| i.kind == "bin").map(|i| i.id.clone()).collect();
        for (n, bin) in bins.iter().enumerate() {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            let flags: Vec<String> = b.items.iter().filter(|i| i.kind == "flag" && pr::flag_owner(&i.id).0 == bin).map(|i| pr::flag_owner(&i.id).1.to_string()).collect();
            let port = 18700 + n as u16;
            let Some(args) = pr::server_args(bin, &flags, port) else { continue };
            let Ok(r) = sandbox.exec(id, &pr::observe_script(bin, &args, port, &public_get)).await else { continue };
            let (up, seen, fail) = pr::parse_observe(&r.output);
            let src = format!("observe:{bin}");
            if up {
                for (ep, code) in seen.into_iter().filter(|(_, c)| c != "000" && c != "0" && !c.is_empty()) {
                    if let Some(it) = b.items.iter_mut().find(|i| i.kind == "endpoint" && i.id == ep) {
                        it.evidence.push(pr::Evidence { probe: "P7".into(), src: src.clone(), excerpt: format!("observed: {code}") });
                        observed += 1;
                    }
                }
                if let Some(it) = b.items.iter_mut().find(|i| i.kind == "bin" && &i.id == bin) {
                    it.evidence.push(pr::Evidence { probe: "P7".into(), src: src.clone(), excerpt: format!("observed: answered on 127.0.0.1:{port}") });
                }
            } else {
                let hint = pr::start_hint(&fail);
                // A start failure explains later retires: a hint on the bin.
                if let Some(it) = b.items.iter_mut().find(|i| i.kind == "bin" && &i.id == bin) {
                    it.evidence.push(pr::Evidence { probe: "P7".into(), src: src.clone(), excerpt: hint.clone() });
                }
                first_fail.get_or_insert((src, hint));
            }
            any_up |= up;
        }
        // No server came up: the first failure is a hint on every endpoint too.
        if let (false, Some((src, hint))) = (any_up, first_fail) {
            for it in b.items.iter_mut().filter(|i| i.kind == "endpoint" && i.evidence.len() < 8) {
                it.evidence.push(pr::Evidence { probe: "P7".into(), src: src.clone(), excerpt: hint.clone() });
            }
        }
        // MCP servers: tools/list.
        let mcp_owners: Vec<String> = {
            let mut v: Vec<String> = b.items.iter().filter(|i| i.kind == "mcp-tool").map(|i| i.id.split(' ').next().unwrap_or("").to_string()).filter(|o| bins.contains(o)).collect();
            v.sort();
            v.dedup();
            v
        };
        for owner in mcp_owners {
            if self.stop.load(Ordering::SeqCst) || pr::never_run(&owner) {
                continue;
            }
            let Ok(r) = sandbox.exec(id, &pr::mcp_observe_script(&owner)).await else { continue };
            for t in pr::parse_tools_list(&r.output) {
                b.add("mcp-tool", &format!("{owner} {t}"), "", "P7", &format!("observe:{owner} tools/list"), "observed: listed by tools/list");
                observed += 1;
            }
        }
        stats.insert("P7".into(), pr::ProbeStat { ok: true, items: observed, ms: t7.elapsed().as_millis() as u64, note: "evidence only: loopback GET on public routes, MCP tools/list".into() });
        let _ = sandbox.exec(id, &format!("rm -rf {}/srv {}/chunk.* 2>/dev/null; true", pr::SCRATCH, pr::SCRATCH)).await;
        block.items = b.items;
        block.candidates = b.candidates;
        block.probes = stats;
        self.log(format!("{slug}: probe: {} strong item(s), {} candidate(s), {} observed, in {} s", block.items.len(), block.candidates.len(), observed, t0.elapsed().as_secs())).await;
        block
    }

    /// Mine the box the player already has open.
    pub async fn attach(self: &Arc<Self>, sandbox: Arc<SandboxManager>, manager: WorkspaceManager, kernel: Arc<Kernel>, id: String) -> Result<MinerStatus> {
        let s = sandbox.list().await.into_iter().find(|x| x.id == id).ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))?;
        self.begin(vec![s.slug]).await?;
        self.spawn(sandbox, manager, kernel, vec![Job::Session(id)]);
        Ok(self.status().await)
    }

    fn spawn(self: &Arc<Self>, sandbox: Arc<SandboxManager>, manager: WorkspaceManager, kernel: Arc<Kernel>, jobs: Vec<Job>) {
        let me = self.clone();
        super::runconfig::set_root(manager.root());
        let ctx = crate::agent_events::child(crate::agent_events::Actor::Miner);
        tokio::spawn(crate::agent_events::scope_ctx(ctx, async move {
            for job in jobs {
                if me.stop.load(Ordering::SeqCst) {
                    break;
                }
                let slug = match &job {
                    Job::Slug(s) | Job::Retest(s, ..) | Job::Prove(s, ..) | Job::Coverage(s) | Job::Replay(s, _) => s.clone(),
                    Job::Session(id) => sandbox.list().await.into_iter().find(|x| &x.id == id).map(|x| x.slug).unwrap_or_default(),
                };
                // Per-run switches never outlive the run that set them.
                me.proven_scripts.store(false, Ordering::SeqCst);
                me.probe_on.store(false, Ordering::SeqCst);
                me.gap_lean.store(false, Ordering::SeqCst);
                me.bad_reply_nudge.store(false, Ordering::SeqCst);
                me.intent_on.store(false, Ordering::SeqCst);
                {
                    let mut s = me.status.lock().await;
                    s.queue.retain(|q| q != &slug);
                    s.current = Some(slug.clone());
                    s.step = 0;
                    s.veins_done = 0;
                    s.veins_total = 0;
                    s.skills_found = 0;
                    s.workers = 0;
                    s.session_ids.clear();
                }
                // Run the job in its own task so a panic in it is caught here:
                // the Miner reports it and moves on instead of staying
                // "running" forever, and the job's box lease is dropped by the
                // unwind, so its box is ejected (just below).
                // The post-batch package (run config `package_after_batch`,
                // default off) goes to the library this job worked in.
                let pkg_lib = match &job {
                    Job::Coverage(_) | Job::Session(_) => None,
                    Job::Replay(_, o) => Some(o.lib.clone()),
                    Job::Retest(_, _, _, _, Some(lib)) => Some(lib.clone()),
                    _ => Some(real_lib()),
                };
                let run = {
                    let (m, sb, mg, k) = (me.clone(), sandbox.clone(), manager.clone(), kernel.clone());
                    let bench = match &job {
                        Job::Replay(_, o) => Some(o.lib.clone()),
                        Job::Retest(_, _, _, _, Some(lib)) => Some(lib.clone()),
                        _ => None,
                    };
                    me.shadow_job.store(bench.is_some(), Ordering::SeqCst);
                    tokio::spawn(crate::agent_events::scope_ctx(crate::agent_events::current(), async move {
                        match bench {
                            // Every library path of this job (and the mining
                            // and batches it runs) resolves to the shadow.
                            Some(lib) => BENCH_LIB.scope(lib, m.mine_one(&sb, &mg, &k, &job)).await,
                            None => m.mine_one(&sb, &mg, &k, &job).await,
                        }
                    }))
                };
                let joined = run.await;
                me.shadow_job.store(false, Ordering::SeqCst);
                if let (Some(lib), Ok(Ok(_))) = (&pkg_lib, &joined) {
                    if let Some(line) = package::after_batch(manager.root(), &slug, lib) {
                        me.log(line).await;
                    }
                }
                // The OpenRouter backend never outlives its job.
                if let Some(l) = super::openrouter::end_job() {
                    me.log(format!(
                        "{slug}: OpenRouter `{}` run total: {} call(s), {} input tokens ({} cached, {} cache-write), {} output tokens, ${:.4}{}{}",
                        l.model,
                        l.total.calls,
                        l.total.prompt_tokens,
                        l.total.cached_tokens,
                        l.total.cache_write_tokens,
                        l.total.completion_tokens,
                        l.total.cost_usd,
                        if l.pauses.is_empty() { String::new() } else { format!("; {} usage-limit pause(s), last: {}", l.pauses.len(), l.pauses.last().map(|p| clip_line(&p.reason, 160)).unwrap_or_default()) },
                        l.stopped.map(|w| format!("; {w}")).unwrap_or_default()
                    ))
                    .await;
                }
                let mut r = match joined {
                    Ok(Ok(n)) => MinerResult { slug: slug.clone(), skills: n, ok: true, note: if n == 0 { "nothing worth mining".into() } else { format!("{n} skills") } },
                    Ok(Err(e)) => MinerResult { slug: slug.clone(), skills: 0, ok: false, note: e.to_string() },
                    Err(e) => MinerResult {
                        slug: slug.clone(),
                        skills: 0,
                        ok: false,
                        note: if e.is_panic() { "the job crashed (a SkillBridge bug); its box was ejected".into() } else { "the job was cancelled".into() },
                    },
                };
                // The job is over, so its lease is gone. Any box it didn't
                // eject (an error path, a panic) goes now, before the next
                // job can start one: never two Miner boxes at once.
                for id in sandbox.reap_orphans().await {
                    me.log(format!("{slug}: ejected box {id}, which the job left behind")).await;
                }
                // Tools mode only: a run stopped by an agent tools failure is
                // reported as stopped on that error, whatever it saved.
                if let Some(e) = me.status.lock().await.last_error.clone().filter(|e| e.slug == slug) {
                    r.ok = false;
                    r.note = format!("stopped: {} ({}); {} skill(s) saved, unfinished veins left in the queue", e.message, e.batch, r.skills);
                }
                me.log(format!("{}: {}", r.slug, r.note)).await;
                me.status.lock().await.done.push(r);
            }
            let mut s = me.status.lock().await;
            s.running = false;
            s.current = None;
            s.session_id = None;
            s.session_ids.clear();
            s.workers = 0;
            s.phase.clear();
        }));
    }

    async fn phase(&self, p: &str) {
        self.status.lock().await.phase = p.into();
    }

    async fn mine_one(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, job: &Job) -> Result<usize> {
        // FAIL LOUD at run start: a cartridge that declares a run config never
        // mines with generic defaults when it is missing or doesn't parse.
        let gate_slug = match job {
            Job::Slug(s) | Job::Retest(s, ..) | Job::Prove(s, ..) | Job::Coverage(s) | Job::Replay(s, _) => s.clone(),
            Job::Session(id) => sandbox.list().await.into_iter().find(|x| &x.id == id).map(|x| x.slug).unwrap_or_default(),
        };
        if !gate_slug.is_empty() {
            self.run_config_gate(manager.root(), &gate_slug).await?;
        }
        // Model backend for this job: OpenRouter only when its run config
        // asked for it (REPLAY options, or a MINE start); Claude otherwise.
        // Set by the outermost job only: a REPLAY's own mining and coverage
        // jobs keep the REPLAY's backend (they used to turn it off).
        let depth = JobDepth::enter(&self.job_depth);
        let BackendPlan::Set(or_cfg) = self.backend_plan(job, depth.outer) else {
            return Box::pin(self.mine_one_body(sandbox, manager, kernel, job)).await;
        };
        let wants_or = or_cfg.is_some();
        match super::openrouter::activate(or_cfg, manager.root(), &gate_slug).await {
            Ok(Some(r)) => {
                self.log(format!(
                    "{gate_slug}: model backend OpenRouter `{}` (max {} output tokens per reply; {})",
                    r.cfg.model,
                    r.cfg.max_tokens,
                    r.cfg.cap_usd.map(|c| format!("per-run cap {}", super::openrouter::usd(c))).unwrap_or_else(|| "no per-run cap: the key's own limit is the ceiling".into())
                ))
                .await;
            }
            Ok(None) => {}
            Err(e) if wants_or => return Err(Error::Other(format!("OpenRouter backend: {e}"))),
            Err(_) => {}
        }
        Box::pin(self.mine_one_body(sandbox, manager, kernel, job)).await
    }

    /// Which backend `mine_one` sets for `job`. Only the outermost job sets
    /// one (REPLAY options, or a MINE start; Claude otherwise); a job run
    /// inside another (a REPLAY's mining, coverage and gap jobs) inherits it.
    fn backend_plan(&self, job: &Job, outer: bool) -> BackendPlan {
        if !outer {
            return BackendPlan::Inherit;
        }
        BackendPlan::Set(match job {
            Job::Replay(_, o) => o.openrouter.clone(),
            Job::Slug(_) => self.or_start.lock().ok().and_then(|c| c.clone()),
            _ => None,
        })
    }

    async fn mine_one_body(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, job: &Job) -> Result<usize> {
        // The Miner's box has no timer. It lives exactly as long as this
        // lease: every path out of this job (done, error, panic) drops it,
        // and a box whose lease is gone is ejected by the reaper.
        let lease = BoxLease::new();
        // Host-service relays of this job's box (dropped with the job).
        let mut host_guard: Option<super::hostsvc::Guard> = None;
        match job {
            Job::Retest(slug, names, p2, w, _) => return self.run_batch(sandbox, manager, kernel, slug, BatchKind::Retest, names, *p2, *w, lease).await,
            Job::Prove(slug, p2, w) => return self.run_batch(sandbox, manager, kernel, slug, BatchKind::Prove, &[], *p2, *w, lease).await,
            Job::Replay(slug, o) => {
                drop(lease);
                return Box::pin(self.replay(sandbox, manager, kernel, slug, o)).await;
            }
            _ => {}
        }
        let id = match job {
            Job::Session(id) => id.clone(),
            Job::Slug(slug) | Job::Retest(slug, ..) | Job::Prove(slug, ..) | Job::Coverage(slug) | Job::Replay(slug, _) => {
                self.log(format!("{slug}: inserting cartridge")).await;
                // SAFETY: the host services the box recipe declares (and
                // nothing else) are relayed into the box; see `hostsvc`.
                let cfg = super::runconfig::load(manager.root(), slug).map_err(Error::Other)?;
                host_guard = super::hostsvc::start(slug, &cfg.host_service).map_err(|e| Error::Other(format!("host service relay: {e}")))?;
                let host_mounts: Vec<(PathBuf, String)> = host_guard.iter().map(|g| g.mount()).collect();
                let s = if (self.tools_wanted() || self.intent_on.load(Ordering::SeqCst)) && matches!(job, Job::Slug(_)) {
                    // Agent tools: the read-only helpers and fixture bank go in the mining box.
                    if let Some(m) = self.mode_label() {
                        super::taskroute::set_measure(Some(&m));
                    }
                    let mounts = match super::helpers::prepare(manager.root(), slug) {
                        Ok((h, fx)) => {
                            let mut m = host_mounts.clone();
                            m.push((h, super::helpers::BOX_HELPERS.to_string()));
                            if let Some(fx) = fx {
                                m.push((fx, super::helpers::BOX_FIXTURES.to_string()));
                            }
                            m
                        }
                        Err(e) => {
                            self.log(format!("{slug}: agent tools: couldn't write the helpers ({e}); the box gets none")).await;
                            host_mounts.clone()
                        }
                    };
                    sandbox.start_job_with_mounts(manager, slug, BoxOwner::Miner, &lease, &mounts).await?
                } else {
                    if let Some(m) = self.mode_label() {
                        super::taskroute::set_measure(Some(&m));
                    }
                    sandbox.start_job_with_mounts(manager, slug, BoxOwner::Miner, &lease, &host_mounts).await?
                };
                s.id
            }
        };
        self.status.lock().await.session_id = Some(id.clone());
        // Let the install finish (up to 20 min). A failed install is logged,
        // not fatal: many skills only need the files.
        for _ in 0..600 {
            match sandbox.list().await.into_iter().find(|x| x.id == id) {
                Some(c) if c.status == SessionStatus::Running && c.play.setup_status != "running" => {
                    if c.play.setup_status == "failed" {
                        self.log(format!("{}: install step failed; mining from the files", c.slug)).await;
                    }
                    break;
                }
                Some(c) if c.status == SessionStatus::Failed => return Err(Error::Other("the box failed to start".into())),
                None => return Err(Error::Other("the box went away".into())),
                _ => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        }
        let (cart, session) = sandbox.coop_context(&id).await?;
        let slug = session.slug.clone();
        self.lock_down(sandbox, &id, &slug, true).await?;
        let _keep_relays = &host_guard;
        let out_skills = sandbox.out_dir(&id).await.ok_or_else(|| Error::Other("no /out".into()))?.join("skills");
        std::fs::create_dir_all(&out_skills)?;
        // REPLAY mines from zero: the box's Quick Load cache carries the real
        // library's skills and fix log (.dos/skills, .dos/fixes). Move them
        // out of the box's view for the run and back before it is ejected.
        let hidden = if in_bench() { mastery::hide_dos(&cart, &id) } else { vec![] };

        if let Job::Coverage(_) = job {
            self.phase("scanning").await;
            let root = manager.root().to_path_buf();
            let help = sandbox.exec(&id, &dry_scan_script(&declared_bins(&cart))).await.map(|r| r.output).unwrap_or_default();
            let n = super::coverage::listed_commands(&help).len();
            self.status.lock().await.veins_total = n;
            self.log(format!("{slug}: scanning the surface: {n} listed commands")).await;
            let groups = self.flag_groups(kernel, &slug, &root, &help).await;
            let s = self.scan_surface(sandbox, &id, &cart, &slug, &root, &help, groups).await;
            mastery::unhide_dos(&hidden);
            let _ = sandbox.eject(&id, false, "coverage").await;
            let c = super::coverage::compute(&root, &slug);
            super::coverage::write_report(&root, &c);
            self.log(format!("{slug}: coverage {}% (proven {}%) across {} items: {} commands read, {} files", c.score, c.proven_score, c.total, s.command_help.len(), s.veins.len())).await;
            return Ok(c.total);
        }

        // 1. PROSPECT
        self.phase("prospecting").await;
        let veins = prospect(&cart);
        std::fs::write(out_skills.join("ORE.json"), serde_json::to_string_pretty(&veins)?)?;
        let shipped = take_shipped(&cart, &out_skills, &slug, &veins);
        let root = manager.root().to_path_buf();
        super::taskroute::set_root(&root);
        let lib_dir = root.join(lib_dir()).join(SKILLS);
        let veins_done = load_veins_done(&root, &slug, "wet");
        // The program's own help list is the front end of wet: every command
        // it lists that no wet skill covers yet is a wet vein too.
        let help = sandbox.exec(&id, &dry_scan_script(&declared_bins(&cart))).await.map(|r| r.output).unwrap_or_default();
        let bins: Vec<String> = help.lines().filter_map(|l| l.strip_prefix("@@BIN ")).map(|b| b.trim().to_string()).collect();
        let groups = self.flag_groups(kernel, &slug, &root, &help).await;
        self.scan_surface(sandbox, &id, &cart, &slug, &root, &help, groups.clone()).await;
        let lib_wet: Vec<String> = library(&root).into_iter().filter(|k| k.slug == slug && k.kind == "wet").map(|k| k.name).collect();
        let mut wet_text = String::new();
        for n in &lib_wet {
            wet_text.push_str(&skill_text(&lib_dir.join(n)));
        }
        for n in skill_dirs(&out_skills) {
            wet_text.push_str(&skill_text(&out_skills.join(n)));
        }
        let mut hveins: Vec<Vein> = help_veins(&help).into_iter().filter(|v| !covered(v, &wet_text)).collect();
        // Flag veins: one per flag group no wet skill covers yet.
        let fveins: Vec<Vein> = groups.iter().filter(|g| !super::coverage::flag_group_covered(g, &wet_text)).map(|g| g.vein()).collect();
        let n_flag = fveins.len();
        hveins.extend(fveins);
        let all_rest: Vec<&Vein> = veins.iter().filter(|v| v.kind != "shipped-skill").chain(hveins.iter()).collect();
        let mut rest: Vec<&Vein> = all_rest.iter().copied().filter(|v| !veins_done.contains(&v.path)).collect();
        // REPLAY gap loop: this run mines the targeted gap veins (from the
        // saved surface) instead of the prospected queue; same pipeline.
        let gap_wet: Vec<Vein> = if in_bench() { self.gap_targets.lock().ok().and_then(|t| t.as_ref().map(|t| t.wet.clone())).unwrap_or_default() } else { vec![] };
        let targeted = in_bench() && self.gap_targets.lock().is_ok_and(|t| t.is_some());
        if targeted {
            rest = gap_wet.iter().collect();
        }
        let count = |k: &str| veins.iter().filter(|v| v.kind == k).count();
        self.log(format!(
            "{slug}: prospect found {} veins: {} shipped skills, {} docs, {} playbooks, {} examples, {} CLIs, {} scripts, {} MCP, plus {} help-list commands no wet skill covers yet{}",
            veins.len() + hveins.len(),
            shipped.len(),
            count("docs"),
            count("playbook"),
            count("example"),
            count("cli"),
            count("script"),
            count("mcp"),
            hveins.len() - n_flag,
            if n_flag > 0 { format!(", plus {n_flag} flag-group veins") } else { String::new() }
        ))
        .await;
        if targeted {
            self.log(format!("{slug}: gap loop: mining {} targeted wet vein(s) instead of the prospected queue", rest.len())).await;
        } else if rest.len() < all_rest.len() {
            self.log(format!("{slug}: {} wet veins were mined in an earlier run; picking up the other {}", all_rest.len() - rest.len(), rest.len())).await;
        }
        self.status.lock().await.skills_found = shipped.len();
        let lib_names: Vec<String> = library(&root).into_iter().filter(|k| k.slug == slug).map(|k| k.name).collect();

        // 1b. COMPILE (v2): CLI command veins become skills with no model.
        //     What the compiler can't do, or what fails prove, goes on to P2
        //     as before; a proven one goes to P2 too, last, to enrich.
        let v2 = self.v2.load(Ordering::SeqCst);
        let compile_only = v2 && self.compile_only.load(Ordering::SeqCst);
        if v2 && !self.stop.load(Ordering::SeqCst) {
            // Every compiled vein still goes to P2: a failed one with what the
            // compiler tried, a proven one as an "enrich" vein after all the
            // others (the upgrade never changes WHAT is mined).
            let passed = self.compile_stage(sandbox, kernel, &id, &root, &out_skills, &slug, &rest, &lib_names, compile_only).await;
            rest = p2_order(&rest, &passed);
        }

        // 2. MINE WET in batches, fresh context each. After each batch Domain
        //    OS runs every new skill's verify script itself.
        let mut steps = 0usize;
        let mut end = if compile_only { BatchEnd::Done } else { self.mine_lens(sandbox, kernel, &id, &cart, &session, &root, &out_skills, "wet", &rest, &lib_names, None, &mut steps).await };

        // 2v. PARKED (v2): Claude hit its usage wall. Dry runs now on the
        //     cheap tier from the wet skills so far, then (when asked) the
        //     job waits for the reset and mines the rest of wet.
        let mut parks = 0usize;
        while let BatchEnd::Parked(until) = end {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            let d = self.dry_stage(sandbox, kernel, &id, &cart, &session, &root, &out_skills, &slug, &help, &bins, &lib_names, &mut steps).await?;
            if !self.wait_reset.load(Ordering::SeqCst) || parks >= MAX_PARKS {
                break;
            }
            parks += 1;
            let wait = until.saturating_sub(super::taskroute::now_s()).min(MAX_PARK_SECS);
            self.log(format!("{slug}: Claude is paused; dry is {}. Waiting {} min for the reset, then wet picks up at the next vein ({parks}/{MAX_PARKS})", if matches!(d, BatchEnd::Done) { "up to date" } else { "partly done" }, wait / 60)).await;
            self.phase("waiting-reset").await;
            let t_end = super::taskroute::now_s() + wait;
            while super::taskroute::now_s() < t_end && !self.stop.load(Ordering::SeqCst) {
                let _ = sandbox.extend(&id, 10).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            let done_now = load_veins_done(&root, &slug, "wet");
            let rest2: Vec<&Vein> = rest.iter().copied().filter(|v| !done_now.contains(&v.path)).collect();
            end = self.mine_lens(sandbox, kernel, &id, &cart, &session, &root, &out_skills, "wet", &rest2, &lib_names, None, &mut steps).await;
        }

        if matches!(end, BatchEnd::Done | BatchEnd::Error) && !compile_only && !self.stop.load(Ordering::SeqCst) {
            end = self.dry_stage(sandbox, kernel, &id, &cart, &session, &root, &out_skills, &slug, &help, &bins, &lib_names, &mut steps).await?;
        }
        match end {
            BatchEnd::NoModel => self.log(format!("{slug}: P2 isn't connected, so only the shipped skills were taken. Connect Claude in Settings to mine the rest.")).await,
            BatchEnd::OutOfCredits => self.log(format!("{slug}: P2 ran out of Claude usage. Everything mined so far is saved; MINE this cartridge again once your usage resets and it picks up at the next vein.")).await,
            BatchEnd::Parked(_) => self.log(format!("{slug}: P2 ran out of Claude usage (v2 parked it; dry ran on the cheap tier). Everything mined so far is saved; MINE again after the reset and it picks up at the next vein.")).await,
            _ => {}
        }

        // 2b. PROVE: anything still unproven goes back to P2 for a verify
        //     script, so nothing is left UNTESTED. Dry skills go first.
        if matches!(end, BatchEnd::Done | BatchEnd::Error) && !compile_only && !self.stop.load(Ordering::SeqCst) {
            // Mining keeps its one box to the end (no swap: /out holds the
            // whole run), so this box is never recycled.
            let mut bx = WarmBox { id: id.clone(), cart: cart.clone(), session: session.clone(), out_skills: out_skills.clone(), lease: None, recycled: 0, fresh: false, suspect: false, dead: false, shared: false, tag: String::new(), gate: None };
            self.prove_dir(sandbox, kernel, manager, &mut bx, true, None).await;
        }

        // 3. ASSAY + report
        self.phase("assaying").await;
        let mut table = String::new();
        let mut n = 0;
        if let Ok(rd) = std::fs::read_dir(&out_skills) {
            let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.join("SKILL.md").is_file()).collect();
            dirs.sort();
            for d in dirs {
                if let Some(name) = assay(&d, &slug, None) {
                    let f = parse_front(&std::fs::read_to_string(out_skills.join(&name).join("SKILL.md")).unwrap_or_default());
                    table.push_str(&format!("| {} | {} | {} |\n", name, use_when(&f).replace('|', "/"), status_of(&f)));
                    n += 1;
                }
            }
        }
        let mut report = std::fs::read_to_string(out_skills.join("REPORT.md")).unwrap_or_default();
        if !report.to_lowercase().contains("verdict") {
            report = format!("Verdict: {}\n\n{report}", if n > 0 { "MINE" } else { "SKIP" });
        }
        report.push_str(&format!(
            "\n\n## Skill Library ({n} skills, {} veins prospected)\n\n| skill | use when | status |\n|---|---|---|\n{table}",
            veins.len()
        ));
        std::fs::write(out_skills.join("REPORT.md"), report)?;

        // 4. FINISH
        self.phase("finishing").await;
        mastery::unhide_dos(&hidden);
        let rep = finish(sandbox, manager, &id).await?;
        Ok(rep.skills.len())
    }
}

impl Miner {
    /// DERIVE DRY for the wet skills mined so far (v1's stage 2a, also run
    /// by v2 while Claude is parked).
    #[allow(clippy::too_many_arguments)]
    async fn dry_stage(&self, sandbox: &Arc<SandboxManager>, kernel: &Arc<Kernel>, id: &str, cart: &Path, session: &super::Session, root: &Path, out_skills: &Path, slug: &str, help: &str, bins: &[String], lib_names: &[String], steps: &mut usize) -> Result<BatchEnd> {
        // 2a. DERIVE DRY: every wet skill gets the prompts a user types to
        //     use it, derived only from wet skills and the source, and
        //     checked against them by SkillBridge.
        let g = Grounder::new(wet_skills(root, slug, out_skills), help.to_string(), bins.to_vec(), cart.to_path_buf());
        let mut dveins = dry_veins(root, slug, out_skills, &g);
        // REPLAY gap loop: the targeted dry veins (wet skills whose dry skills
        // must cover named items), plus the wet skills this run mined.
        let gap_dry: Option<Vec<Vein>> = if in_bench() { self.gap_targets.lock().ok().and_then(|t| t.as_ref().map(|t| t.dry.clone())) } else { None };
        if let Some(gd) = gap_dry {
            let new_wet: Vec<String> = skill_dirs(out_skills).into_iter().filter(|n| g.wet.get(n).is_some_and(|d| d.starts_with(out_skills))).collect();
            let mut dv: Vec<Vein> = gd.into_iter().filter(|v| g.wet.contains_key(v.path.trim_start_matches("wet:"))).collect();
            for v in dveins {
                if new_wet.iter().any(|n| v.path == format!("wet:{n}")) && !dv.iter().any(|x| x.path == v.path) {
                    dv.push(v);
                }
            }
            self.log(format!("{slug}: gap loop: {} targeted dry vein(s)", dv.len())).await;
            dveins = dv;
        }
        std::fs::write(out_skills.join("ORE-dry.json"), serde_json::to_string_pretty(&dveins)?)?;
        self.log(format!("{slug}: {} of {} wet skills still need dry prompts", dveins.len(), g.wet.len())).await;
        let wet_ref = out_skills.parent().map(|o| o.join("wet-ref")).unwrap_or_else(|| out_skills.join(".wet-ref"));
        stage_wet_ref(root, slug, out_skills, &wet_ref);
        let mut taken = lib_names.to_vec();
        taken.extend(skill_dirs(out_skills));
        let drest: Vec<&Vein> = dveins.iter().collect();
        let mut end = self.mine_lens(sandbox, kernel, id, cart, session, root, out_skills, "dry", &drest, &taken, Some(&g), steps).await;
        // v2: dry veins the cheap pass left uncovered (no files, or
        // rejected by grounding) get one pass on Claude.
        if self.v2.load(Ordering::SeqCst) && matches!(end, BatchEnd::Done | BatchEnd::Error) && !self.stop.load(Ordering::SeqCst) {
            let left = dry_veins(root, slug, out_skills, &g);
            if !left.is_empty() {
                self.log(format!("{slug}: {} dry vein(s) go up to Claude after the cheap pass", left.len())).await;
                let mut taken = lib_names.to_vec();
                taken.extend(skill_dirs(out_skills));
                let lrest: Vec<&Vein> = left.iter().collect();
                self.force_strong.store(true, Ordering::SeqCst);
                end = self.mine_lens(sandbox, kernel, id, cart, session, root, out_skills, "dry", &lrest, &taken, Some(&g), steps).await;
                self.force_strong.store(false, Ordering::SeqCst);
            }
        }
        let _ = std::fs::remove_dir_all(&wet_ref);
        let left = dry_veins(root, slug, out_skills, &g);
        self.log(format!(
            "{slug}: dry coverage {} of {} wet skills{}",
            g.wet.len() - left.len(),
            g.wet.len(),
            if left.is_empty() { String::new() } else { format!("; still uncovered (MINE again to retry): {}", left.iter().take(12).map(|v| v.path.trim_start_matches("wet:")).collect::<Vec<_>>().join(", ")) }
        ))
        .await;
        Ok(end)
    }

    /// v2 COMPILE: every CLI command vein the compiler can turn into a skill
    /// with no model. SkillBridge proves each one; returns the veins whose
    /// compiled skill passed, with its skill name. Every vein still goes on
    /// to P2: a failed one with what was tried, a passed one to enrich
    /// (queued after the others; see `p2_order`).
    #[allow(clippy::too_many_arguments)]
    async fn compile_stage(&self, sandbox: &Arc<SandboxManager>, kernel: &Arc<Kernel>, id: &str, root: &Path, out_skills: &Path, slug: &str, rest: &[&Vein], lib_names: &[String], compile_only: bool) -> Vec<String> {
        use super::compile::{self, Outcome};
        self.phase("compiling").await;
        let cmds: Vec<&Vein> = rest.iter().copied().filter(|v| v.kind == "command").collect();
        self.log(format!("{slug}: v2 compiler: {} command vein(s) to try with no model", cmds.len())).await;
        let mut taken: Vec<String> = lib_names.to_vec();
        taken.extend(skill_dirs(out_skills));
        let bank = compile::Bank::load(&compile::fixtures_dir(root, slug));
        self.log(format!("{slug}: v2 compiler: fixture bank {} ({} file(s){})", bank.dir.display(), bank.files(), if bank.raw.is_some() { " + raw-binary profile" } else { "" })).await;
        // Resume: veins proven by an earlier run whose enrich P2 hasn't run yet.
        let mut compiled = load_compiled(root, slug);
        let mut earlier: Vec<(String, String)> = vec![];
        let mut wrote: Vec<(String, String, String)> = vec![];
        let mut notes = std::collections::HashMap::new();
        for (i, v) in cmds.iter().enumerate() {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            if let Some(n) = compiled.get(&v.path) {
                if out_skills.join(n).join("SKILL.md").is_file() || lib_names.contains(n) {
                    earlier.push((v.path.clone(), n.clone()));
                    continue;
                }
            }
            let _ = sandbox.extend(id, 10).await;
            let what = v.title.split_once(": ").map(|x| x.1).unwrap_or("");
            match compile::compile(sandbox, id, slug, out_skills, &v.path, what, &taken, &bank).await {
                Outcome::Wrote(n) => {
                    taken.push(n.clone());
                    wrote.push((n, v.path.clone(), what.to_string()));
                }
                Outcome::Fail(why) => {
                    notes.insert(v.path.clone(), why);
                }
            }
            let mut st = self.status.lock().await;
            st.veins_done = i + 1;
            st.veins_total = cmds.len();
        }
        let names: Vec<String> = wrote.iter().map(|w| w.0.clone()).collect();
        let names = tag_new(out_skills, &names, "wet", lib_names);
        let (names, credits) = self.dedup_new(root, slug, out_skills, names).await;
        // A compiled vein whose skill duplicates a proven one counts as proven by it.
        let credited: Vec<(String, String)> = wrote.iter().filter_map(|w| credits.iter().find(|c| c.draft == w.0).map(|c| (w.1.clone(), c.skill.clone()))).collect();
        let wrote: Vec<(String, String, String)> = wrote.into_iter().filter(|w| names.contains(&w.0)).collect();
        // Better descriptions from the cheap tier (never Claude, never in a
        // compile-only run); the template text stays when it can't.
        if !compile_only && !names.is_empty() && super::taskroute::cheap_ready(kernel).await {
            for chunk in wrote.chunks(10) {
                let items: Vec<(String, String, String)> = chunk
                    .iter()
                    .map(|(n, path, _)| {
                        let md = std::fs::read_to_string(out_skills.join(n).join("SKILL.md")).unwrap_or_default();
                        let help = md.split("```").nth(1).unwrap_or("").to_string();
                        (n.clone(), path.clone(), help)
                    })
                    .collect();
                if let Ok(r) = super::taskroute::ask(kernel, slug, super::taskroute::TaskKind::Describe, None, "You write Agent Skills descriptions for CLI commands.", &compile::describe_prompt(&items), 4000, 120).await {
                    for (n, d) in compile::parse_descriptions(&r.text, &items) {
                        let p = out_skills.join(&n).join("SKILL.md");
                        if let Ok(md) = std::fs::read_to_string(&p) {
                            if std::fs::write(&p, compile::set_description(&md, &d)).is_ok() {
                                crate::agent_events::skill_file_written(id, slug, &n, "SKILL.md");
                            }
                        }
                    }
                }
            }
        }
        let tally = if names.is_empty() { "nothing to check".to_string() } else { self.verify_all(sandbox, id, out_skills, &names).await };
        self.log(format!("{slug}: v2 compiler wrote {} skill(s) of {} command veins; checked by SkillBridge: {tally}", names.len(), cmds.len())).await;
        let mut passed: Vec<(String, String)> = credited;
        for (n, path, _) in &wrote {
            let ok = std::fs::read_to_string(out_skills.join(n).join("SKILL.md")).is_ok_and(|m| status_of(&parse_front(&m)) == "pass");
            if ok {
                passed.push((path.clone(), n.clone()));
            } else {
                notes.insert(path.clone(), format!("its compiled skill {n} failed SkillBridge's prove"));
            }
        }
        // Proven veins are NOT marked done here: they are done once their
        // enrich batch has run in P2 (mine_lens marks them like any vein).
        for (path, n) in &passed {
            compiled.insert(path.clone(), n.clone());
        }
        if !passed.is_empty() {
            save_compiled(root, slug, &compiled);
        }
        let failed = notes.len();
        if let Ok(mut m) = self.compile_notes.lock() {
            *m = notes;
        }
        let mut all: Vec<(String, String)> = earlier;
        all.extend(passed.iter().cloned());
        if let Ok(mut m) = self.compile_enrich.lock() {
            *m = all.iter().cloned().collect();
        }
        let passed: Vec<String> = passed.into_iter().map(|p| p.0).collect();
        self.log(format!(
            "{slug}: v2 compiler: {} vein(s) proven with no model{}; {failed} go on to P2 with what was tried, and all {} proven go on to P2 last to enrich{}",
            passed.len(),
            if all.len() > passed.len() { format!(" (+{} from an earlier run)", all.len() - passed.len()) } else { String::new() },
            all.len(),
            if compile_only { " (not in this compile-only run)" } else { "" }
        ))
        .await;
        let _ = std::fs::write(
            root.join(".dos").join("v2").join(format!("{slug}.compile.json")),
            serde_json::to_string_pretty(&serde_json::json!({ "proven": passed, "notes": self.compile_notes.lock().map(|m| m.clone()).unwrap_or_default() })).unwrap_or_default(),
        );
        all.into_iter().map(|p| p.0).collect()
    }
}

/// `lean_names` for this run's own skills in /out: the ones from the
/// batch's veins (wet: or naming one of its commands; dry: derived from its
/// wet skills).
fn lean_out(out_skills: &Path, lens: &str, batch: &[&Vein]) -> Vec<String> {
    let paths: Vec<&str> = batch.iter().map(|v| v.path.as_str()).collect();
    let cmds: Vec<&str> = batch.iter().filter(|v| v.kind == "command").map(|v| v.path.as_str()).collect();
    let wets: Vec<&str> = paths.iter().map(|p| p.trim_start_matches("wet:")).collect();
    let mut out = vec![];
    for n in skill_dirs(out_skills) {
        let Ok(md) = std::fs::read_to_string(out_skills.join(&n).join("SKILL.md")) else { continue };
        let f = parse_front(&md);
        let vein = meta(&f, "skillbridge-vein").unwrap_or("").trim().trim_matches(|c| c == '"' || c == '\'').to_string();
        let dry = kind_of(&f) == "dry";
        let hit = if lens == "dry" {
            dry && (paths.contains(&vein.as_str()) || list_meta(&f, "skillbridge-wet").iter().any(|w| wets.contains(&w.as_str())))
        } else {
            !dry && (paths.contains(&vein.as_str()) || (!cmds.is_empty() && {
                let t = skill_text(&out_skills.join(&n));
                cmds.iter().any(|c| super::coverage::has_token(&t, c))
            }))
        };
        if hit {
            out.push(n);
        }
    }
    out.sort();
    out
}

/// How many of these skills are proven now.
fn unproven_count_proved(out_skills: &Path, names: &[String]) -> usize {
    names.iter().filter(|n| std::fs::read_to_string(out_skills.join(n).join("SKILL.md")).is_ok_and(|m| status_of(&parse_front(&m)) == "pass")).count()
}

/// Mark a skill failed with a reason (SkillBridge's own check, no model).
fn mark_fail(p: &Path, why: &str) {
    let Ok(md) = std::fs::read_to_string(p) else { return };
    let mut f = parse_front(&md);
    set_meta(&mut f, "skillbridge-verified", "fail");
    set_meta(&mut f, "skillbridge-fail", &clip_line(why, 220));
    set_meta(&mut f, "skillbridge-fail-at", &crate::cartridge::now_ms().to_string());
    del_meta(&mut f, "skillbridge-proof");
    del_meta(&mut f, "skillbridge-run");
    let _ = std::fs::write(p, render_front(&f));
}

const DRY_ONESHOT_SYSTEM: &str = "You write DRY skills for SkillBridge. A DRY skill is the prompt a user types to an agent to use a program, plus exactly how that prompt is carried out. \
It is derived ONLY from the WET skills given to you (they know the program from source to front end) and the program's own help text. Nothing from memory, guesses or other programs. \
Never add, guess, shorten or rename a command, subcommand, flag or path: SkillBridge checks every one against the wet skills and the source and rejects the whole skill if one isn't there. \
Answer with files only, each as:\n=== FILE: <skill-name>/<path> ===\n<content>\n=== END FILE ===\nAllowed paths: SKILL.md, scripts/run.sh, scripts/verify.sh, assets/<file>. No other text.";

/// The one prompt for a dry batch: the rules, the wet skills in full, the help.
fn dry_prompt(g: &Grounder, batch: &[&Vein], taken: &[String], n: usize, of: usize) -> String {
    // SAFETY: the wet skills and help text are cartridge-derived: cleaned
    // (hidden unicode, HTML comments, lines addressing the agent removed).
    let (p, found) = super::safety::clean_prompt_text(&dry_prompt_raw(g, batch, taken, n, of));
    if !found.is_empty() {
        eprintln!("miner: prompt-injection scan of the dry prompt: {}", found.join("; "));
    }
    p
}

fn dry_prompt_raw(g: &Grounder, batch: &[&Vein], taken: &[String], n: usize, of: usize) -> String {
    let mut p = format!("Dry batch {n} of {of}.\n\n{DRY_FILE_RULES}\nTaken skill names (pick new ones): {}\n\n", if taken.is_empty() { "none".into() } else { taken.join(", ") });
    for v in batch {
        let name = v.path.trim_start_matches("wet:");
        let text = g.wet.get(name).map(|d| skill_text(d)).unwrap_or_default();
        p.push_str(&format!("##### WET SKILL `{name}` (its whole folder) #####\n{}\n\n", clip_chars(&text, DRY_WET_CHARS)));
        if v.kind == gaploop::GAP_DRY_KIND {
            // Gap loop only: the surface items no dry skill covers yet.
            p.push_str(&format!("SkillBridge's coverage check: no dry skill covers these from `{name}` yet; cover each one: {}\n\n", v.title));
        }
    }
    if !g.help.trim().is_empty() {
        p.push_str(&format!("##### THE PROGRAM'S HELP TEXT #####\n{}\n", clip_chars(&g.help, DRY_HELP_CHARS)));
    }
    p
}

fn clip_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    s.chars().take(n).collect::<String>() + "\n[... cut ...]"
}

const DRY_FILE_RULES: &str = "For EVERY wet skill below, cover every scenario it holds (each input kind, mode, option, output and error case) with dry skills; a dry skill may use several wet skills. \
SKILL.md: front matter `name: <skill-name>` (lowercase a-z0-9 and single hyphens, what the user wants in a user's words), `description: \"<what the user gets>. Use when the user asks <phrasings>.\"`, then `metadata:` with two-space indented `skillbridge-vein: \"wet:<first wet skill>\"`, `skillbridge-kind: \"dry\"`, `skillbridge-wet: \"<comma list of the wet skills it uses>\"`, `skillbridge-verified: \"untested\"`. \
Body sections: ## Prompts (exact prompts a user types, one per line, `<placeholders>` for inputs); ## Carried out by (wet skill names); ## Steps (commands copied character for character from the wet skills, in ```bash blocks); ## Output; ## When NOT to use. \
When the job can run on this Linux box (no device, macOS, GPU, network or key needed), also write scripts/run.sh (line 1 `#!/usr/bin/env bash`, line 2 `# usage: scripts/run.sh <inputs>`, line 3 `set -euo pipefail`; exits 2 with usage when an input is missing; runs ONLY commands, flags and paths its Steps show; writes files under ${OUT_DIR:-/out}/<skill-name>/) and scripts/verify.sh (builds a tiny input with printf/node or a fixture under assets/, runs `bash \"$(dirname \"$0\")/run.sh\" <args>`, checks the result's content and exits non-zero when wrong; no `|| true`, no faked output). \
When it can't run here, write no scripts and add `skillbridge-needs: \"<what it needs>\"` to metadata (`reference` for pure docs). Every wet skill below must be named by at least one dry skill.";

/// REPLAY `gap_lean_prompt`: a one-shot reply's skills that take a taken
/// (library) name get a new one (`<name>-use`, `-use-2`, ...) in their file
/// paths and `name:` line, so they are written instead of dropped.
fn rename_taken(text: &str, taken: &[String], out_skills: &Path) -> String {
    let mut names: Vec<String> = vec![];
    let mut rest = text;
    while let Some(i) = rest.find("=== FILE: ") {
        let after = &rest[i + 10..];
        let Some(eol) = after.find(" ===") else { break };
        if let Some((skill, _)) = after[..eol].trim().split_once('/') {
            if taken.iter().any(|t| t == skill) && !names.iter().any(|n| n == skill) {
                names.push(skill.to_string());
            }
        }
        rest = &after[eol..];
    }
    let mut out = text.to_string();
    let mut used: Vec<String> = vec![];
    for n in names {
        let mut i = 1;
        let mut new = spec_name(&format!("{n}-use"));
        while taken.contains(&new) || used.contains(&new) || out_skills.join(&new).exists() || text.contains(&format!("=== FILE: {new}/")) {
            i += 1;
            new = spec_name(&format!("{n}-use-{i}"));
        }
        out = out.replace(&format!("=== FILE: {n}/"), &format!("=== FILE: {new}/")).replace(&format!("\nname: {n}\n"), &format!("\nname: {new}\n"));
        used.push(new);
    }
    out
}

/// Write a one-shot reply's files as new skill folders. Returns the new
/// folder names. Folders that exist, taken names and odd paths are skipped.
fn write_reply_files(out_skills: &Path, text: &str, taken: &[String]) -> Vec<String> {
    let mut made: Vec<String> = vec![];
    let mut skipped: Vec<String> = vec![];
    let mut rest = text;
    while let Some(i) = rest.find("=== FILE: ") {
        let after = &rest[i + 10..];
        let Some(eol) = after.find(" ===") else { break };
        let path = after[..eol].trim().to_string();
        let body_start = after[eol + 4..].find('\n').map(|k| eol + 4 + k + 1).unwrap_or(after.len());
        let body_all = &after[body_start..];
        let end = body_all.find("=== END FILE ===").or_else(|| body_all.find("=== FILE: ")).unwrap_or(body_all.len());
        let body = body_all[..end].trim_end_matches(['\n', '\r']).to_string() + "\n";
        rest = &body_all[end..];
        let Some((skill, rel)) = path.split_once('/') else { continue };
        let ok_rel = rel == "SKILL.md" || rel == "scripts/run.sh" || rel == "scripts/verify.sh" || (rel.starts_with("assets/") && rel.len() > 7 && !rel[7..].contains('/'));
        if !ok_rel || rel.contains("..") || spec_name(skill) != skill {
            continue;
        }
        if skipped.iter().any(|s| s == skill) {
            continue;
        }
        let dir = out_skills.join(skill);
        if !made.iter().any(|m| m == skill) {
            if taken.iter().any(|t| t == skill) || dir.exists() {
                skipped.push(skill.to_string());
                continue;
            }
            made.push(skill.to_string());
        }
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&p, body);
    }
    // A folder with no SKILL.md isn't a skill.
    made.retain(|m| {
        let ok = out_skills.join(m).join("SKILL.md").is_file();
        if !ok {
            let _ = std::fs::remove_dir_all(out_skills.join(m));
        }
        ok
    });
    made
}

fn skill_dirs(d: &Path) -> Vec<String> {
    std::fs::read_dir(d).map(|r| r.flatten().filter(|e| e.path().join("SKILL.md").is_file()).map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default()
}

/// Every wet skill of this cartridge, this run's over the library's.
fn wet_skills(root: &Path, slug: &str, out_skills: &Path) -> std::collections::HashMap<String, PathBuf> {
    let lib = root.join(lib_dir()).join(SKILLS);
    let mut m = std::collections::HashMap::new();
    for k in library(root).into_iter().filter(|k| k.slug == slug && k.kind == "wet") {
        m.insert(k.name.clone(), lib.join(&k.name));
    }
    for n in skill_dirs(out_skills) {
        if std::fs::read_to_string(out_skills.join(&n).join("SKILL.md")).is_ok_and(|md| kind_of(&parse_front(&md)) == "wet") {
            m.insert(n.clone(), out_skills.join(&n));
        }
    }
    m
}

/// Wet skills no dry skill names yet: the dry veins.
fn dry_veins(root: &Path, slug: &str, out_skills: &Path, g: &Grounder) -> Vec<Vein> {
    let mut have = std::collections::HashSet::new();
    let lib = root.join(lib_dir()).join(SKILLS);
    let mut dry_mds: Vec<String> = library(root).into_iter().filter(|k| k.slug == slug && k.kind == "dry").filter_map(|k| std::fs::read_to_string(lib.join(&k.name).join("SKILL.md")).ok()).collect();
    dry_mds.extend(skill_dirs(out_skills).into_iter().filter_map(|n| std::fs::read_to_string(out_skills.join(n).join("SKILL.md")).ok()).filter(|md| kind_of(&parse_front(md)) == "dry"));
    for md in dry_mds {
        for w in meta(&parse_front(&md), "skillbridge-wet").unwrap_or("").split(',') {
            have.insert(w.trim().to_string());
        }
    }
    let mut v: Vec<Vein> = g
        .wet
        .iter()
        .filter(|(n, _)| !have.contains(*n))
        .map(|(n, d)| {
            let f = parse_front(&std::fs::read_to_string(d.join("SKILL.md")).unwrap_or_default());
            Vein { kind: "wet".into(), path: format!("wet:{n}"), title: clip_line(&use_when(&f), 140) }
        })
        .collect();
    v.sort_by(|a, b| a.path.cmp(&b.path));
    v
}

/// Copy every wet skill of this cartridge (library + this run) into the box
/// as `<out>/wet-ref/<name>.md`, so the dry lens can read them.
fn stage_wet_ref(root: &Path, slug: &str, out_skills: &Path, to: &Path) {
    let _ = std::fs::create_dir_all(to);
    let lib = root.join(lib_dir()).join(SKILLS);
    let put = |dir: &Path, name: &str| {
        if let Ok(md) = std::fs::read_to_string(dir.join(name).join("SKILL.md")) {
            if kind_of(&parse_front(&md)) == "wet" {
                let _ = std::fs::write(to.join(format!("{name}.md")), md);
                let _ = copy_tree(&dir.join(name), &to.join(name));
            }
        }
    };
    for k in library(root).into_iter().filter(|k| k.slug == slug) {
        put(&lib, &k.name);
    }
    for n in skill_dirs(out_skills) {
        put(out_skills, &n);
    }
}

/// After a batch: tag new skills with their lens. A dry skill that took a
/// name the library already holds is renamed `<name>-use` so it never
/// overwrites a wet one.
/// REPLAY `bad_reply_nudge`: most notes per batch for a reply that isn't one JSON object.
const MAX_NUDGES: usize = 2;
const BAD_REPLY_NOTE: &str = "Your last reply was not one JSON object, so nothing ran and no files were written. Answer again with exactly one JSON object as the rules say. Write each file with its own short command (one heredoc per file) instead of putting file contents in `say`.";

/// The note after a step reply that was tool-call markup written as text.
const MARKUP_STEP_NOTE: &str = "Your last reply was tool-call markup written as plain text (`{marker}`), so nothing ran and no files were written. There is no tool-call API in this loop: answer with exactly one JSON object as the rules say, with the shell command in `run`. Never write tool-call markup.";

/// A step reply holding tool-call markup (`text_tool_markup`) with nothing
/// to run: nudge once, fail loud on a repeat right after a nudge or past
/// `MARKUP_NUDGES_MAX` in one batch. Never parsed into a command.
#[derive(Debug, PartialEq)]
enum MarkupStep {
    Nudge(&'static str),
    Fail(String),
}

fn markup_step(say: &str, nudged_last: bool, nudges: usize) -> MarkupStep {
    let marker = super::openrouter::text_tool_markup(say).unwrap_or("?");
    if nudged_last {
        return MarkupStep::Fail(format!("({marker}) again right after a corrective nudge"));
    }
    if nudges >= super::openrouter::MARKUP_NUDGES_MAX as usize {
        return MarkupStep::Fail(format!("({marker}) {} times in this batch ({nudges} corrective nudges already sent)", nudges + 1));
    }
    MarkupStep::Nudge(marker)
}

/// A step whose reply didn't parse: its text came back as `say` (raw JSON or a fenced block).
fn bad_reply(say: &str) -> bool {
    let t = say.trim_start();
    t.starts_with('{') || t.starts_with("```")
}

/// One step's output cap and time limit (what coop's step calls use).
const STEP_MAX_TOKENS: u32 = 6000;
const STEP_SECS: u64 = 180;

/// The note after a reply that held no JSON step (a progress line or a
/// plan with nothing to run and no done=true).
const NOT_A_STEP_NOTE: &str = "Your last reply was not one JSON object, so nothing ran and the batch is not finished. Answer with exactly one JSON object as the rules say: the next shell command in `run`, or, when every vein in this batch is mined, the one-line tally with done=true.";

/// One step reply as the loop reads it: the step (exactly what coop's
/// parser makes of the reply), whether the reply held one JSON object, and
/// whether that object itself said done=true. coop's parser reads a reply
/// with no command as done when `done` is missing, and a reply that is not
/// JSON at all as done; neither is the model finishing.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StepReply {
    pub st: coop::Step,
    pub json: bool,
    pub said_done: bool,
}

pub(crate) fn read_step(text: &str, model: String) -> StepReply {
    match coop::parse_reply(text) {
        Some((say, run, done)) => {
            // The same object coop parsed (first `{` to last `}`).
            let said_done = match (text.find('{'), text.rfind('}')) {
                (Some(a), Some(b)) => text.get(a..=b).and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok()).and_then(|v| v.get("done").and_then(serde_json::Value::as_bool)) == Some(true),
                _ => false,
            };
            StepReply { st: coop::Step { say, run, done, model, simulated: false }, json: true, said_done }
        }
        None => StepReply { st: coop::Step { say: coop::clip(text.trim(), 400), run: None, done: true, model, simulated: false }, json: false, said_done: false },
    }
}

fn claude_label(model: &str) -> String {
    format!("Claude Code · {}", model.trim_start_matches("claude-"))
}

/// One step through a router provider (coop's `step_with`, reply kept).
async fn router_step(provider: Arc<dyn crate::kernel::providers::LlmProvider>, system: &str, user: &str) -> Result<StepReply> {
    let req = crate::kernel::providers::ChatRequest { system: system.into(), messages: vec![crate::kernel::providers::Message { role: "user".into(), content: user.into() }], max_tokens: STEP_MAX_TOKENS };
    let res = provider.complete(&req).await?;
    Ok(read_step(&res.text, res.model))
}

/// How a step with nothing to run ends.
#[derive(Debug, PartialEq)]
enum StepEnd {
    /// The model's own finish: one JSON object with done=true.
    Finished,
    /// A JSON step with no command and no done=true: keep going.
    KeepGoing,
    /// No JSON step at all: one note asking for one, then the step again.
    NotAStep,
    /// No JSON step again right after that note: fail loud.
    Fail,
}

fn step_end(r: &StepReply, note_last: bool) -> StepEnd {
    match (r.json, r.said_done) {
        (true, true) => StepEnd::Finished,
        (true, false) => StepEnd::KeepGoing,
        (false, _) if note_last => StepEnd::Fail,
        (false, _) => StepEnd::NotAStep,
    }
}

fn tag_new(out_skills: &Path, new: &[String], lens: &str, taken: &[String]) -> Vec<String> {
    tag_new_with(out_skills, new, lens, taken, false)
}

/// `tag_new`; `rename_wet` (REPLAY `gap_lean_prompt` only): a new wet skill
/// that takes a library skill's name is renamed too, so it never replaces it.
fn tag_new_with(out_skills: &Path, new: &[String], lens: &str, taken: &[String], rename_wet: bool) -> Vec<String> {
    let mut names = vec![];
    for n in new {
        let dir = out_skills.join(n);
        let Ok(md) = std::fs::read_to_string(dir.join("SKILL.md")) else { continue };
        let mut f = parse_front(&md);
        set_meta(&mut f, "skillbridge-kind", lens);
        if rename_wet && f.name != *n {
            // A renamed reply skill: its name follows its folder.
            f.name = n.clone();
        }
        let mut name = n.clone();
        if (lens == "dry" || (rename_wet && lens == "wet")) && taken.contains(n) {
            let suffix = if lens == "dry" { "use" } else { "alt" };
            let mut i = 1;
            name = spec_name(&format!("{n}-{suffix}"));
            while taken.contains(&name) || out_skills.join(&name).exists() {
                i += 1;
                name = spec_name(&format!("{n}-{suffix}-{i}"));
            }
            f.name = name.clone();
            if std::fs::rename(&dir, out_skills.join(&name)).is_err() {
                name = n.clone();
                f.name = n.clone();
            }
        }
        let _ = std::fs::write(out_skills.join(&name).join("SKILL.md"), render_front(&f));
        names.push(name);
    }
    names
}

const DRY_RULES: &str = "LENS: DRY SKILLS. This replaces steps 1-2 of SKILL MINING; steps 3-5 still apply. \
Each vein is a WET skill: /out/wet-ref/<name>.md, with its folder (references, scripts, assets) at /out/wet-ref/<name>/. Wet skills know this program from source to front end. \
A DRY skill is the prompt a user types to an agent to use this program, plus exactly how that prompt is carried out. It is derived ONLY from wet skills and the source in /cartridge. Nothing from memory, guesses or other programs.\n\
1. Read every wet skill in the batch in full, with its folder. Where it points into the source, read that source in /cartridge.\n\
2. Cover every scenario each wet skill holds (each input kind, mode, option, output, and its error cases) with dry skills at /out/skills/<name>/SKILL.md. name: what the user wants, in a user's words. description: what the user gets, then `Use when the user asks ...` with the phrasings. Body sections: ## Prompts (the exact prompts a user types, one per line, every scenario); ## Carried out by (the wet skill names); ## Steps (commands copied character for character from the wet skills or the source, `<placeholders>` for the user's inputs); ## Output; ## When NOT to use. metadata: `skillbridge-vein: wet:<name>`, `skillbridge-kind: dry`, `skillbridge-wet: <comma list of the wet skills it uses>` (required).\n\
3. GROUNDING: SkillBridge checks every command, subcommand, flag and path in your Steps and code against the wet skills named in skillbridge-wet and the source. One that isn't there rejects the whole skill. Never add, guess, shorten or rename anything.\n\
4. Every wet skill in the batch must end up named by at least one dry skill. Never write into an existing skill folder; every name you pick must be new (the goal lists taken names).\n";

const PROVE_RULES: &str = "PROVE SKILLS. SkillBridge will run each skill's `scripts/verify.sh` itself, from /cartridge, and set its status from the exit code. \
You never set `skillbridge-verified` yourself; a model saying it passed doesn't count. For each skill listed:\n\
1. Read /out/skills/<name>/SKILL.md, then try its steps in this box with the cartridge's own files.\n\
2. Write /out/skills/<name>/scripts/run.sh: the script that DOES the job, so it can be run again with no model. Line 1 `#!/usr/bin/env bash`, line 2 `# usage: scripts/run.sh <the user's inputs, as in Steps>`, then `set -euo pipefail`. It takes the user's inputs as arguments in the order the Steps' <placeholders> appear, prints usage and exits 2 when one is missing, runs the Steps' commands exactly (for a dry skill, only commands, flags and paths its Steps show: SkillBridge rejects anything else), and prints the result (files go under ${OUT_DIR:-/out}/<name>/). No shell functions, no prompts, no fixtures in it. \
Then write /out/skills/<name>/scripts/verify.sh: it runs `bash \"$(dirname \"$0\")/run.sh\"` on a tiny input (make fixtures under /out/skills/<name>/assets/) and exits non-zero if the result is wrong (check the output, not just the exit code). verify.sh must call run.sh, so what's proven is what does the job. \
No `|| true`, no faked output, no script that only echoes, greps docs or lists files: SkillBridge rejects those.\n\
3. If a step is wrong, fix SKILL.md so it matches what really works.\n\
4. Only when the skill truly can't run in this box, write no script and add `skillbridge-needs: <what it needs>` to its metadata (e.g. `an Android device over adb`, `a GPU`, `an API key for X`, `network`). For a skill that is pure reference with nothing to run, use `skillbridge-needs: reference`.\n\
Run each verify.sh once yourself to see it pass. When every listed skill has a script or a needs line, give a one-line tally and set done=true.";

impl Miner {
    /// Mine one lens (wet: source to front end; dry: derived user prompts) in
    /// batches, resumable through that lens's veins file.
    #[allow(clippy::too_many_arguments)]
    async fn mine_lens(&self, sandbox: &Arc<SandboxManager>, kernel: &Arc<Kernel>, id: &str, cart: &Path, session: &super::Session, root: &Path, out_skills: &Path, lens: &str, rest: &[&Vein], taken: &[String], ground: Option<&Grounder>, steps: &mut usize) -> BatchEnd {
        let slug = session.slug.clone();
        let mut veins_done = load_veins_done(root, &slug, lens);
        {
            let mut s = self.status.lock().await;
            s.phase = if lens == "dry" { "mining-dry".into() } else { "mining".into() };
            s.lens = lens.into();
            s.veins_total = rest.len();
            s.veins_done = 0;
        }
        let mut end = BatchEnd::Done;
        let mut errors = 0;
        let gap_batch = self.gap_batch.load(Ordering::SeqCst);
        // REPLAY `intent_loop`: each targeted wet vein is one intent (a batch of one).
        let intent_mode = lens == "wet" && ground.is_none() && self.intent_mode_on();
        let size = if lens == "dry" {
            DRY_BATCH
        } else if intent_mode {
            1
        } else if gap_batch > 0 && in_bench() && self.gap_targets.lock().is_ok_and(|t| t.is_some()) {
            // REPLAY `gap_batch`: a targeted run's wet batches hold fewer
            // veins (a gap vein carries many items; 6 of them overran the
            // batch's steps in an earlier run).
            gap_batch
        } else {
            BATCH
        };
        let batches = rest.len().div_ceil(size);
        // Each lens gets room for every batch it has.
        let mut budget = *steps + MAX_STEPS.max(batches * BATCH_STEPS);
        if intent_mode {
            // Room for every intent's sessions (first try + replan); the
            // intent ledger is what bounds the run.
            budget = budget.max(*steps + batches * self.intent_turns() * (1 + intent::MAX_REPLANS as usize));
        }
        let cap = self.wet_cap.load(Ordering::SeqCst);
        if lens == "wet" && cap > 0 && in_bench() {
            budget = budget.min(*steps + cap);
        }
        let wet_batches = self.wet_batches.load(Ordering::SeqCst);
        // A lean gap-loop batch's goal names only the relevant skills; a new
        // skill that takes any library name is still renamed in code
        // (`taken` keeps the whole library).
        let lean = (in_bench() && self.gap_lean.load(Ordering::SeqCst)) && self.gap_targets.lock().is_ok_and(|t| t.is_some());
        for (bi, batch) in rest.chunks(size).enumerate() {
            if self.stop.load(Ordering::SeqCst) || *steps >= budget {
                break;
            }
            if lens == "wet" && wet_batches > 0 && bi >= wet_batches && in_bench() {
                self.log(format!("{slug}: REPLAY wet batch cap reached ({wet_batches} batch(es))")).await;
                break;
            }
            if intent_mode && self.intent_budget_out() {
                self.log(format!("{slug}: intent budget at its reserve; {} intent(s) left for the next run", rest.len() - bi)).await;
                break;
            }
            let before = skill_dirs(out_skills);
            let enrich = self.compile_enrich.lock().map(|m| m.clone()).unwrap_or_default();
            // A dry batch must never change a skill that's already there, and
            // an enrich batch never changes the compiled skill it starts from.
            let snap_files: Vec<std::path::PathBuf> = if lens == "dry" {
                before.iter().map(|n| out_skills.join(n).join("SKILL.md")).collect()
            } else {
                batch.iter().filter_map(|v| enrich.get(&v.path)).flat_map(|n| ["SKILL.md", "scripts/run.sh", "scripts/verify.sh"].map(|f| out_skills.join(n).join(f))).collect()
            };
            let snap: Vec<(std::path::PathBuf, String)> = snap_files.into_iter().filter_map(|p| std::fs::read_to_string(&p).ok().map(|m| (p, m))).collect();
            let mut have = before.clone();
            if lean {
                // Gap loop, lean prompt: only the skills for this batch's veins,
                // from the library AND from this run's own /out (the run's
                // earlier batches); clashing names are still renamed on write.
                have = lean_out(out_skills, lens, batch);
                have.extend(self.lean_names(root, &slug, lens, batch));
            } else {
                have.extend(taken.iter().cloned());
            }
            have.sort();
            have.dedup();
            let notes = self.compile_notes.lock().map(|m| m.clone()).unwrap_or_default();
            let goal_of = |vs: &[&Vein], have: &[String]| -> String {
                let list = vs.iter().map(|v| vein_line(v, &notes, &enrich)).collect::<Vec<_>>().join("\n");
                if lens == "dry" {
                    format!("{DRY_RULES}\nMine dry batch {} of {batches}. Veins:\n{list}\nTaken skill names (pick new ones): {}", bi + 1, if have.is_empty() { "none".into() } else { have.join(", ") })
                } else {
                    format!("Mine batch {} of {batches}. Veins:\n{list}\nSkills already mined (don't repeat them): {}", bi + 1, if have.is_empty() { "none".into() } else { have.join(", ") })
                }
            };
            // SAFETY: cartridge text (vein titles from its docs) is cleaned
            // before it reaches the model; clean text is unchanged.
            let (goal, found) = super::safety::clean_prompt_text(&goal_of(batch, &have));
            if !found.is_empty() {
                self.log(format!("{slug}: prompt-injection scan of cartridge text ({lens} batch {}): {}", bi + 1, found.join("; "))).await;
            }
            let wet = lens == "wet" && ground.is_none();
            self.in_wet.store(wet, Ordering::SeqCst);
            let t_batch = std::time::Instant::now();
            // Agent tools: one Claude Code session for the whole batch; the
            // veins it finished come back. A tools failure stops the run
            // (BatchEnd::ToolsFailed); the one-step path never takes over.
            let mut tools_done: Option<Vec<String>> = None;
            // Skills the intent loop already verified (SkillBridge's run); not run twice.
            let mut pre_verified: Vec<String> = vec![];
            // OpenRouter backend only: tokens and $ are tallied per vein (batch).
            let or_label = format!("{lens}: {}", batch.iter().map(|v| v.path.as_str()).collect::<Vec<_>>().join(", "));
            self.or_label(&or_label);
            end = match (lens, ground) {
                ("dry", Some(g)) => {
                    *steps += 1;
                    self.status.lock().await.step = *steps;
                    if lean {
                        // The prompt names the batch's library skills only; a
                        // reply that takes any library name is renamed on write.
                        self.dry_oneshot_lean(kernel, id, &slug, g, batch, &have, taken, out_skills, bi + 1, batches).await
                    } else {
                        self.dry_oneshot(kernel, id, &slug, g, batch, &have, out_skills, bi + 1, batches).await
                    }
                }
                _ if wet && intent_mode => {
                    let (e, done, ver) = self.intent_run(sandbox, id, cart, session, out_skills, batch[0], &goal, taken, lean, steps).await;
                    tools_done = Some(done);
                    pre_verified = ver;
                    e
                }
                _ if wet && self.tools_on() => {
                    let taken_all: Vec<String> = have.clone();
                    let goal_for = |vs: &[&Vein]| {
                        let mut h = taken_all.clone();
                        h.extend(skill_dirs(out_skills).into_iter().filter(|n| !taken_all.contains(n)));
                        h.sort();
                        h.dedup();
                        super::safety::clean_prompt_text(&goal_of(vs, &h)).0
                    };
                    let (e, done) = self.p2_session(sandbox, kernel, id, cart, session, out_skills, batch, &goal_for, steps, budget, &format!("{slug}/{lens}/{}", bi + 1)).await;
                    tools_done = Some(done);
                    e
                }
                _ => {
                    // The same turn budget as an agent session for this batch.
                    let max = TOOLS_MAX_TURNS.min(budget.saturating_sub(*steps)).max(1);
                    self.p2_batch(sandbox, kernel, id, cart, session, &goal, max, steps).await
                }
            };
            self.in_wet.store(false, Ordering::SeqCst);
            self.or_log(&slug, &or_label).await;
            if wet && self.measure_on() {
                if let Ok(mut a) = self.ab.lock() {
                    a.ms += t_batch.elapsed().as_millis() as u64;
                }
            }
            for (p, m) in &snap {
                if std::fs::read_to_string(p).ok().as_deref() != Some(m.as_str()) {
                    if let Some(d) = p.parent() {
                        let _ = std::fs::create_dir_all(d);
                    }
                    let _ = std::fs::write(p, m);
                }
            }
            if let (Some(done), BatchEnd::Parked(_) | BatchEnd::OutOfCredits | BatchEnd::ToolsFailed) = (&tools_done, &end) {
                // Tools mode keeps per-vein progress at a usage wall: the
                // veins a skill already came from are done, and their new
                // skills are verified now (SkillBridge's own run). After a
                // tools failure only the veins proved before it are here (the
                // session's other new skills were already removed); the rest
                // of the batch stays queued untouched.
                if !done.is_empty() {
                    veins_done.extend(done.iter().cloned());
                    save_veins_done(root, &slug, lens, &veins_done);
                    self.gap_mark_ran(done, &[]);
                    let new: Vec<String> = skill_dirs(out_skills).into_iter().filter(|n| !before.contains(n)).collect();
                    let new = tag_new_with(out_skills, &new, lens, taken, lean);
                    let (new, _) = self.dedup_new(root, &slug, out_skills, new).await;
                    let to_verify: Vec<String> = new.iter().filter(|n| !pre_verified.contains(n)).cloned().collect();
                    let tally = self.verify_all(sandbox, id, out_skills, &to_verify).await;
                    let why = if end == BatchEnd::ToolsFailed { "stopped on an agent tools failure" } else { "stopped at the usage wall" };
                    self.log(format!("{slug}: {lens} batch {} {why}; {} of its veins are done; checked by SkillBridge: {tally}", bi + 1, done.len())).await;
                    if self.measure_on() {
                        if let Ok(mut a) = self.ab.lock() {
                            a.veins += done.len();
                            a.skills_new += new.len();
                        }
                    }
                    let mut s = self.status.lock().await;
                    s.veins_done = (s.veins_done + done.len()).min(rest.len());
                    s.skills_found = skill_dirs(out_skills).len();
                }
            }
            if end == BatchEnd::NoModel || end == BatchEnd::OutOfCredits || matches!(end, BatchEnd::Parked(_) | BatchEnd::ToolsFailed) {
                break;
            }
            if end == BatchEnd::Error {
                errors += 1;
                if errors >= 2 {
                    self.log(format!("{slug}: P2 failed two {lens} batches in a row; stopping here. MINE again to pick up where it stopped.")).await;
                    break;
                }
                continue;
            }
            errors = 0;
            let n_done = match &tools_done {
                Some(done) => {
                    veins_done.extend(done.iter().cloned());
                    done.len()
                }
                None => {
                    veins_done.extend(batch.iter().map(|v| v.path.clone()));
                    batch.len()
                }
            };
            save_veins_done(root, &slug, lens, &veins_done);
            self.gap_mark_ran(tools_done.as_deref().unwrap_or(&[]), if tools_done.is_some() { &[] } else { batch });
            let new: Vec<String> = skill_dirs(out_skills).into_iter().filter(|n| !before.contains(n)).collect();
            let mut new = tag_new_with(out_skills, &new, lens, taken, lean);
            if wet && self.measure_on() {
                if let Ok(mut a) = self.ab.lock() {
                    a.wet_batches += 1;
                    a.veins += n_done;
                    a.skills_new += new.len();
                }
            }
            if let Some(g) = ground {
                let mut rejected = vec![];
                new.retain(|n| {
                    let md = std::fs::read_to_string(out_skills.join(n).join("SKILL.md")).unwrap_or_default();
                    match g.check_skill(&md, Some(&out_skills.join(n))) {
                        Ok(_) => true,
                        Err(why) => {
                            let _ = std::fs::remove_dir_all(out_skills.join(n));
                            rejected.push(format!("{n} ({why})"));
                            false
                        }
                    }
                });
                if !rejected.is_empty() {
                    self.log(format!("{slug}: grounding rejected {} dry skill(s): {}", rejected.len(), rejected.join("; "))).await;
                }
            }
            let (new, _) = self.dedup_new(root, &slug, out_skills, new).await;
            let to_verify: Vec<String> = new.iter().filter(|n| !pre_verified.contains(n)).cloned().collect();
            let tally = self.verify_all(sandbox, id, out_skills, &to_verify).await;
            self.log(format!("{slug}: {lens} batch {} checked by SkillBridge: {tally}", bi + 1)).await;
            let mut s = self.status.lock().await;
            s.veins_done = (s.veins_done + batch.len()).min(rest.len());
            s.skills_found = skill_dirs(out_skills).len();
        }
        end
    }

    /// DRY in one reply: SkillBridge puts the batch's wet skills (in full) and
    /// the help list in the prompt; the model answers with the dry skills'
    /// files, which are written as new folders. Grounding, scripts and
    /// proof are checked by SkillBridge afterwards, as for any batch.
    #[allow(clippy::too_many_arguments)]
    async fn dry_oneshot(&self, kernel: &Arc<Kernel>, id: &str, slug: &str, g: &Grounder, batch: &[&Vein], taken: &[String], out_skills: &Path, n: usize, of: usize) -> BatchEnd {
        let prompt = dry_prompt(g, batch, taken, n, of);
        self.log(format!("{slug} · P2: dry batch {n} of {of}: writing dry skills for {}", batch.iter().map(|v| v.path.trim_start_matches("wet:")).collect::<Vec<_>>().join(", "))).await;
        if self.v2.load(Ordering::SeqCst) {
            return self.dry_oneshot_v2(kernel, id, slug, &prompt, taken, out_skills, n).await;
        }
        let t0 = std::time::Instant::now();
        let reply = if super::claude_code::model_ready().await {
            let r = super::claude_code::ask_within(DRY_ONESHOT_SYSTEM, &prompt, DRY_TIMEOUT_SECS).await.map(|(t, _)| t);
            let rs = r.as_ref().map(String::len).map_err(|e| e.to_string());
            super::taskroute::record(slug, super::taskroute::TaskKind::DryDraft, super::taskroute::Tier::Strong, &super::claude_code::strong_label(), DRY_ONESHOT_SYSTEM.len() + prompt.len(), &rs, t0);
            r
        } else {
            let (provider, fell_back) = kernel.router.lock().await.route();
            if fell_back || provider.id() == "simulated" {
                return BatchEnd::NoModel;
            }
            let req = crate::kernel::providers::ChatRequest { system: DRY_ONESHOT_SYSTEM.into(), messages: vec![crate::kernel::providers::Message { role: "user".into(), content: prompt }], max_tokens: 16_000 };
            provider.complete(&req).await.map(|r| r.text)
        };
        let text = match reply {
            Ok(t) => t,
            Err(e) => {
                let e = e.to_string();
                self.log(format!("{slug} · P2 error: {}", clip_line(&e, 240))).await;
                return if out_of_credits(&e) { BatchEnd::OutOfCredits } else { BatchEnd::Error };
            }
        };
        let wrote = write_reply_files(out_skills, &text, taken);
        crate::agent_events::skill_dirs_written(id, slug, out_skills, &wrote);
        if wrote.is_empty() {
            self.log(format!("{slug}: dry batch {n}: the reply held no skill files")).await;
        }
        BatchEnd::Done
    }

    /// REPLAY gap loop: note the gap veins whose batch finished (their items
    /// used a try, even when the run is later cut by the usage limit).
    fn gap_mark_ran(&self, done: &[String], batch: &[&Vein]) {
        if !in_bench() {
            return;
        }
        if let Ok(mut g) = self.gap_ran.lock() {
            if let Some(r) = g.as_mut() {
                r.extend(done.iter().cloned());
                r.extend(batch.iter().map(|v| v.path.clone()));
            }
        }
    }

    /// The DEDUP GATE, before a new skill is saved or proved: a new skill
    /// whose signature (commands + flags + kind + verify's asserts) exactly
    /// matches a PROVEN skill of the cartridge (library or this run) is not
    /// written and not proved; its vein is credited to that skill
    /// (`reports/<slug>.dedup.json`). Returns the skills kept.
    pub(super) async fn dedup_new(&self, root: &Path, slug: &str, out_skills: &Path, new: Vec<String>) -> (Vec<String>, Vec<super::skillindex::Credit>) {
        let (kept, credits) = super::skillindex::gate(root, slug, out_skills, &new);
        if !credits.is_empty() {
            super::skillindex::save_credits(root, slug, &credits);
            self.log(format!(
                "{slug}: dedup gate: {} new skill(s) exactly match a proven skill, so they were not saved or proved; their veins are credited to it: {}",
                credits.len(),
                credits.iter().map(|c| format!("{} -> {}", c.draft, c.skill)).collect::<Vec<_>>().join(", ")
            ))
            .await;
        }
        (kept, credits)
    }

    /// REPLAY `gap_lean_prompt`: the library skills a targeted batch must
    /// not repeat. Wet: the skills from the batch's veins, or naming a
    /// command vein. Dry: the dry skills derived from the batch's wet skills.
    fn lean_names(&self, root: &Path, slug: &str, lens: &str, batch: &[&Vein]) -> Vec<String> {
        let lib = root.join(lib_dir()).join(SKILLS);
        let paths: Vec<&str> = batch.iter().map(|v| v.path.as_str()).collect();
        let cmds: Vec<&str> = batch.iter().filter(|v| v.kind == "command").map(|v| v.path.as_str()).collect();
        let wets: Vec<&str> = paths.iter().map(|p| p.trim_start_matches("wet:")).collect();
        let tried: Vec<String> = vec![];
        let mut out = vec![];
        for k in library(root).into_iter().filter(|k| k.slug == slug) {
            let hit = if lens != "dry" && tried.contains(&k.name) {
                true
            } else if lens == "dry" {
                k.kind == "dry" && (paths.contains(&k.vein.as_str()) || k.wet.iter().any(|w| wets.contains(&w.as_str())))
            } else {
                k.kind != "dry" && (paths.contains(&k.vein.as_str()) || (!cmds.is_empty() && {
                    let t = skill_text(&lib.join(&k.name));
                    cmds.iter().any(|c| super::coverage::has_token(&t, c))
                }))
            };
            if hit {
                out.push(k.name);
            }
        }
        out
    }

    /// `dry_oneshot` with a short name list in the prompt (`show`); the reply
    /// is written with every library name (`taken`) renamed, never dropped.
    #[allow(clippy::too_many_arguments)]
    async fn dry_oneshot_lean(&self, kernel: &Arc<Kernel>, id: &str, slug: &str, g: &Grounder, batch: &[&Vein], show: &[String], taken: &[String], out_skills: &Path, n: usize, of: usize) -> BatchEnd {
        let prompt = dry_prompt(g, batch, show, n, of);
        self.log(format!("{slug} · P2: dry batch {n} of {of}: writing dry skills for {}", batch.iter().map(|v| v.path.trim_start_matches("wet:")).collect::<Vec<_>>().join(", "))).await;
        let t0 = std::time::Instant::now();
        let reply = if super::claude_code::model_ready().await {
            let r = super::claude_code::ask_within(DRY_ONESHOT_SYSTEM, &prompt, DRY_TIMEOUT_SECS).await.map(|(t, _)| t);
            let rs = r.as_ref().map(String::len).map_err(|e| e.to_string());
            super::taskroute::record(slug, super::taskroute::TaskKind::DryDraft, super::taskroute::Tier::Strong, &super::claude_code::strong_label(), DRY_ONESHOT_SYSTEM.len() + prompt.len(), &rs, t0);
            r
        } else {
            let (provider, fell_back) = kernel.router.lock().await.route();
            if fell_back || provider.id() == "simulated" {
                return BatchEnd::NoModel;
            }
            let req = crate::kernel::providers::ChatRequest { system: DRY_ONESHOT_SYSTEM.into(), messages: vec![crate::kernel::providers::Message { role: "user".into(), content: prompt }], max_tokens: 16_000 };
            provider.complete(&req).await.map(|r| r.text)
        };
        let text = match reply {
            Ok(t) => t,
            Err(e) => {
                let e = e.to_string();
                self.log(format!("{slug} · P2 error: {}", clip_line(&e, 240))).await;
                return if out_of_credits(&e) { BatchEnd::OutOfCredits } else { BatchEnd::Error };
            }
        };
        let wrote = write_reply_files(out_skills, &rename_taken(&text, taken, out_skills), taken);
        crate::agent_events::skill_dirs_written(id, slug, out_skills, &wrote);
        if wrote.is_empty() {
            self.log(format!("{slug}: dry batch {n}: the reply held no skill files")).await;
        }
        BatchEnd::Done
    }

    /// v2 DRY in one reply: the cheap model drafts first; a reply that
    /// writes no skill files is tried once more on Claude. Grounding and
    /// proof stay SkillBridge's, after the batch, as in v1.
    #[allow(clippy::too_many_arguments)]
    async fn dry_oneshot_v2(&self, kernel: &Arc<Kernel>, id: &str, slug: &str, prompt: &str, taken: &[String], out_skills: &Path, n: usize) -> BatchEnd {
        use super::taskroute::{self as tr, TaskKind, Tier};
        let start = if self.force_strong.load(Ordering::SeqCst) { Some(Tier::Strong) } else { None };
        let mut tiers: Vec<Option<Tier>> = vec![start];
        if start.is_none() {
            tiers.push(Some(Tier::Strong));
        }
        for t in tiers {
            match tr::ask(kernel, slug, TaskKind::DryDraft, t, DRY_ONESHOT_SYSTEM, prompt, 16_000, DRY_TIMEOUT_SECS).await {
                Ok(r) => {
                    let wrote = write_reply_files(out_skills, &r.text, taken);
                    crate::agent_events::skill_dirs_written(id, slug, out_skills, &wrote);
                    if !wrote.is_empty() {
                        self.log(format!("{slug}: dry batch {n}: {} skill(s) drafted by {}", wrote.len(), r.model)).await;
                        return BatchEnd::Done;
                    }
                    self.log(format!("{slug}: dry batch {n}: the {} reply held no skill files", r.model)).await;
                    if r.tier == Tier::Strong {
                        return BatchEnd::Done;
                    }
                }
                Err(e) => {
                    let e = e.to_string();
                    match tr::classify(&e) {
                        tr::ErrClass::Wall(ep) => {
                            let until = tr::cooling(tr::strong_breaker()).unwrap_or_else(|| tr::trip_wall(tr::strong_breaker(), ep));
                            return BatchEnd::Parked(until);
                        }
                        _ => {
                            self.log(format!("{slug} · dry batch {n} error: {}", clip_line(&e, 240))).await;
                            if t == Some(Tier::Strong) {
                                return BatchEnd::Error;
                            }
                        }
                    }
                }
            }
        }
        BatchEnd::Done
    }

    /// Let P2 work one batch goal. Returns how it ended.
    #[allow(clippy::too_many_arguments)]
    async fn p2_batch(&self, sandbox: &Arc<SandboxManager>, kernel: &Arc<Kernel>, id: &str, cart: &Path, session: &super::Session, goal: &str, max: usize, steps: &mut usize) -> BatchEnd {
        #[cfg(test)]
        self.p2_batch_calls.fetch_add(1, Ordering::SeqCst);
        let slug = session.slug.clone();
        let mut history: Vec<Turn> = vec![];
        let mut nudges = 0usize;
        // Replies that wrote a tool call as text markup: nudges sent, and
        // whether the step just before was one.
        let mut markup_nudges = 0usize;
        let mut markup_last = false;
        // Replies that were not one JSON step: notes sent, and whether the
        // step just before was one.
        let mut prose_notes = 0usize;
        let mut prose_last = false;
        for _ in 0..max {
            if self.stop.load(Ordering::SeqCst) {
                return BatchEnd::Done;
            }
            *steps += 1;
            self.status.lock().await.step = *steps;
            let _ = sandbox.extend(id, 10).await;
            // A rate limit (several boxes asking at once) is waited out and
            // the same step tried again; only one that outlasts every wait,
            // or a real usage limit, ends the batch.
            let mut tries = 0usize;
            let v2 = self.v2.load(Ordering::SeqCst);
            let mut cooled = false;
            let st = loop {
                let t0 = std::time::Instant::now();
                let in_chars = goal.len() + history.iter().map(|h| h.command.len() + h.output.len().min(8_000)).sum::<usize>();
                // Lean prompt / A/B measurement: same step, the prompts built
                // here (lean or v1 text) and Claude Code's usage read. Both
                // off: exactly the v1 calls below.
                let (lean, measure) = (self.lean_on(), self.measure_on());
                let r = if lean || measure {
                    let (sys, usr) = coop::step_prompts(cart, session, goal, &history, true, lean);
                    let mode = self.mode_label().unwrap_or_else(|| "measure".into());
                    if v2 {
                        let _ = super::taskroute::take_measured();
                        let r = super::taskroute::ask(kernel, &slug, super::taskroute::TaskKind::WetVein, None, &sys, &usr, STEP_MAX_TOKENS, STEP_SECS).await.map(|r| read_step(&r.text, r.model));
                        let u = super::taskroute::take_measured();
                        self.ab_add(|a| {
                            a.steps += 1;
                            if u != super::claude_code::Usage::default() {
                                a.claude_processes += 1;
                                a.turns += 1;
                            }
                            a.usage.add(&u);
                        });
                        r
                    } else if super::claude_code::model_ready().await {
                        let r = super::claude_code::ask_within_usage(&sys, &usr, STEP_SECS).await.map(|(t, m, u)| (read_step(&t, claude_label(&m)), u));
                        let rs = r.as_ref().map(|(x, _)| x.st.say.len() + x.st.run.as_ref().map(String::len).unwrap_or(0)).map_err(|e| e.to_string());
                        let u = r.as_ref().map(|(_, u)| *u).unwrap_or_default();
                        super::taskroute::record_measured(&slug, super::taskroute::TaskKind::WetVein, super::taskroute::Tier::Strong, &super::claude_code::strong_label(), sys.len() + usr.len(), &rs, t0, &mode, &u, 1);
                        self.ab_add(|a| {
                            a.steps += 1;
                            a.claude_processes += 1;
                            a.turns += 1;
                            a.usage.add(&u);
                        });
                        r.map(|(x, _)| x)
                    } else {
                        let (provider, fell_back) = kernel.router.lock().await.route();
                        if fell_back || provider.id() == "simulated" {
                            return BatchEnd::NoModel;
                        }
                        let model = provider.model().to_string();
                        let r = router_step(provider, &sys, &usr).await;
                        let rs = r.as_ref().map(|x| x.st.say.len() + x.st.run.as_ref().map(String::len).unwrap_or(0)).map_err(|e| e.to_string());
                        super::taskroute::record_measured(&slug, super::taskroute::TaskKind::WetVein, super::taskroute::Tier::Strong, &model, sys.len() + usr.len(), &rs, t0, &mode, &super::claude_code::Usage::default(), 1);
                        self.ab_add(|a| a.steps += 1);
                        r
                    }
                } else if v2 {
                    super::taskroute::ask(kernel, &slug, super::taskroute::TaskKind::WetVein, None, &coop::system_prompt(cart, session, true), &coop::user_prompt(goal, &history), STEP_MAX_TOKENS, STEP_SECS).await.map(|r| read_step(&r.text, r.model))
                } else if super::claude_code::model_ready().await {
                    let r = super::claude_code::ask(&coop::system_prompt(cart, session, true), &coop::user_prompt(goal, &history)).await.map(|(t, m)| read_step(&t, claude_label(&m)));
                    let rs = r.as_ref().map(|x| x.st.say.len() + x.st.run.as_ref().map(String::len).unwrap_or(0)).map_err(|e| e.to_string());
                    super::taskroute::record(&slug, super::taskroute::TaskKind::WetVein, super::taskroute::Tier::Strong, &super::claude_code::strong_label(), in_chars, &rs, t0);
                    r
                } else {
                    let (provider, fell_back) = kernel.router.lock().await.route();
                    if fell_back || provider.id() == "simulated" {
                        return BatchEnd::NoModel;
                    }
                    let model = provider.model().to_string();
                    let r = router_step(provider, &coop::system_prompt(cart, session, true), &coop::user_prompt(goal, &history)).await;
                    let rs = r.as_ref().map(|x| x.st.say.len() + x.st.run.as_ref().map(String::len).unwrap_or(0)).map_err(|e| e.to_string());
                    super::taskroute::record(&slug, super::taskroute::TaskKind::WetVein, super::taskroute::Tier::Strong, &model, in_chars, &rs, t0);
                    r
                };
                if v2 {
                    if let Err(e) = &r {
                        let e = e.to_string();
                        match super::taskroute::classify(&e) {
                            super::taskroute::ErrClass::Wall(ep) => {
                                let until = super::taskroute::cooling(super::taskroute::strong_breaker()).unwrap_or_else(|| super::taskroute::trip_wall(super::taskroute::strong_breaker(), ep));
                                self.log(format!("{slug} · P2: Claude is paused until its reset (in {} min); cheaper work carries on", until.saturating_sub(super::taskroute::now_s()) / 60)).await;
                                return BatchEnd::Parked(until);
                            }
                            super::taskroute::ErrClass::Transient if tries >= P2_BACKOFF_SECS.len() && !cooled => {
                                // A blip that outlasted the backoff: cool a few
                                // minutes and try the same step once more. It
                                // never ends the job.
                                cooled = true;
                                let until = super::taskroute::trip_transient(super::taskroute::strong_breaker());
                                self.log(format!("{slug} · P2 is still rate-limited; cooling {} s, then the same step again", until.saturating_sub(super::taskroute::now_s()))).await;
                                while super::taskroute::now_s() < until {
                                    if self.stop.load(Ordering::SeqCst) {
                                        return BatchEnd::Done;
                                    }
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                }
                                super::taskroute::close(super::taskroute::strong_breaker());
                                continue;
                            }
                            super::taskroute::ErrClass::Transient if tries >= P2_BACKOFF_SECS.len() => {
                                self.log(format!("{slug} · P2 error (rate limit outlasted every wait): {}", clip_line(&e, 200))).await;
                                return BatchEnd::Error;
                            }
                            _ => {}
                        }
                    }
                }
                match r {
                    Err(e) if rate_limited(&e.to_string()) && tries < P2_BACKOFF_SECS.len() => {
                        let wait = P2_BACKOFF_SECS[tries];
                        tries += 1;
                        self.log(format!("{slug} · P2 hit a rate limit; waiting {wait} s, then trying the same step again ({tries}/{})", P2_BACKOFF_SECS.len())).await;
                        for _ in 0..wait {
                            if self.stop.load(Ordering::SeqCst) {
                                return BatchEnd::Done;
                            }
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                    r => break r,
                }
            };
            let reply = match st {
                Ok(s) => s,
                Err(e) => {
                    let e = e.to_string();
                    self.log(format!("{slug} · P2 error: {}", clip_line(&e, 240))).await;
                    return if out_of_credits(&e) { BatchEnd::OutOfCredits } else { BatchEnd::Error };
                }
            };
            let st = reply.st.clone();
            if !st.say.is_empty() {
                self.log(format!("{slug} · P2: {}", st.say.chars().take(240).collect::<String>())).await;
            }
            if st.run.is_some() {
                markup_last = false;
            }
            if st.run.is_some() || reply.json {
                prose_last = false;
            }
            // How the step ends, the same as an agent session's turn: a
            // command runs and the model sees its output (a command is never
            // the last word, even beside done=true); only the model's own
            // JSON finish (no command, done=true) ends the batch.
            match st.run {
                Some(cmd) => match crate::agent_events::scope(crate::agent_events::Actor::P2, sandbox.exec(id, &cmd)).await {
                    Ok(r) if r.code != Some(0) && !r.timed_out && super::pty::no_tty_error(&r.output) => {
                        // A program that needs a terminal: the same command once
                        // more under a pseudo-terminal; the model sees both.
                        self.log(format!("{slug} · P2: the command stopped for lack of a terminal; running it once more under a pseudo-terminal")).await;
                        let again = crate::agent_events::scope(crate::agent_events::Actor::P2, sandbox.exec_tty(id, &cmd, &[], super::EXEC_TIMEOUT_SECS)).await;
                        match again {
                            Ok(t) => {
                                let output = format!("{}\n[SkillBridge: that stopped for lack of a terminal, so it ran once more under a pseudo-terminal (exit {}):]\n{}", r.output, t.code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()), t.output);
                                history.push(Turn { command: cmd, output, code: t.code, note: None })
                            }
                            Err(_) => history.push(Turn { command: cmd, output: r.output, code: r.code, note: None }),
                        }
                    }
                    Ok(r) => history.push(Turn { command: cmd, output: r.output, code: r.code, note: None }),
                    Err(e) => {
                        self.log(format!("{slug}: the box stopped answering: {e}")).await;
                        return BatchEnd::Error;
                    }
                },
                None if st.done && super::openrouter::text_tool_markup(&st.say).is_some() => match markup_step(&st.say, markup_last, markup_nudges) {
                    MarkupStep::Nudge(marker) => {
                        // Tool-call markup as text is not a final answer:
                        // nothing ran. One corrective note, then the step again.
                        markup_nudges += 1;
                        markup_last = true;
                        self.log(format!("{slug} · P2: the reply was tool-call markup as text ({marker}), not one JSON step; nothing ran. Corrective nudge {markup_nudges}/{}: asking for a real step and retrying", super::openrouter::MARKUP_NUDGES_MAX)).await;
                        history.push(Turn { command: String::new(), output: String::new(), code: None, note: Some(MARKUP_STEP_NOTE.replace("{marker}", marker)) });
                        continue;
                    }
                    MarkupStep::Fail(why) => {
                        self.log(format!("{slug} · P2 error: model_tool_protocol: the model wrote its step as tool-call markup text {why}; nothing ran, so this batch fails here instead of ending as a finished batch")).await;
                        return BatchEnd::Error;
                    }
                },
                None if st.done && nudges < MAX_NUDGES && in_bench() && self.bad_reply_nudge.load(Ordering::SeqCst) && bad_reply(&st.say) => {
                    // REPLAY `bad_reply_nudge`: the reply wasn't one JSON
                    // object, so nothing ran and nothing was written.
                    nudges += 1;
                    self.log(format!("{slug} · P2: the reply wasn't one JSON object (nothing ran); asking for it again ({nudges}/{MAX_NUDGES})")).await;
                    history.push(Turn { command: String::new(), output: String::new(), code: None, note: Some(BAD_REPLY_NOTE.into()) });
                    continue;
                }
                None => match step_end(&reply, prose_last) {
                    StepEnd::Finished => return BatchEnd::Done,
                    StepEnd::KeepGoing => history.push(Turn { command: String::new(), output: String::new(), code: None, note: Some("Keep going on your own; the player isn't watching.".into()) }),
                    StepEnd::NotAStep => {
                        // A reply with no JSON step (a progress line, a plan)
                        // is not a finish: nothing ran. One note, the step again.
                        prose_last = true;
                        prose_notes += 1;
                        self.log(format!("{slug} · P2: the reply was not one JSON step (no command, no done=true), so nothing ran and the batch is not finished; asking for the next step ({prose_notes} this batch)")).await;
                        history.push(Turn { command: String::new(), output: String::new(), code: None, note: Some(NOT_A_STEP_NOTE.into()) });
                    }
                    StepEnd::Fail => {
                        self.log(format!("{slug} · P2 error: model_step_protocol: the reply was not one JSON step again right after a note asking for one; nothing ran, so this batch fails here instead of ending as a finished batch")).await;
                        return BatchEnd::Error;
                    }
                },
            }
        }
        // The turn cap, as an agent session's: said, never silent.
        self.log(format!("{slug} · P2: batch hit its {max}-step cap before the model finished it (done=true); counting the batch done")).await;
        BatchEnd::Done
    }

    /// Can this batch run as one agent-tools session? Ok: (server base URL,
    /// Claude Code version, claude binary). Err: why not (a start failure:
    /// the run stops; there is no fallback to the one-step path).
    async fn tools_ready(&self, sandbox: &SandboxManager, id: &str) -> std::result::Result<(String, String, PathBuf), String> {
        let base = super::boxtool::served_base().ok_or("no loopback SkillBridge server to serve box_exec (desktop build, or SKILLBRIDGE_BIND is a non-loopback address)")?;
        let s = sandbox.get(id).await.map_err(|e| e.to_string())?;
        if s.runtime != super::RuntimeKind::Podman || !s.isolated {
            return Err("the box isn't a container (local runtime), so box_exec would run on the host".into());
        }
        // The run's OpenRouter backend drives the same box server itself.
        if let Some(or) = super::openrouter::active() {
            return Ok((base, format!("openrouter {}", or.cfg.model), PathBuf::from("openrouter")));
        }
        if let Some(e) = super::openrouter::claude_refusal("Claude Code tools session") {
            return Err(e);
        }
        let bin = super::claude_code::bin().ok_or("Claude Code isn't installed")?;
        if !super::claude_code::model_ready().await {
            return Err("Claude Code isn't signed in".into());
        }
        let cached = self.claude_version.lock().ok().and_then(|v| v.clone());
        let version = match cached {
            Some(v) => v,
            None => {
                let v = super::claude_code::version().await;
                if let Ok(mut c) = self.claude_version.lock() {
                    *c = Some(v.clone());
                }
                v
            }
        };
        if !super::claude_code::version_at_least(&version, super::claude_code::TOOLS_MIN_VERSION) {
            return Err(format!("Claude Code {version} is older than {}", super::claude_code::TOOLS_MIN_VERSION));
        }
        Ok((base, version, bin))
    }

    #[cfg(test)]
    fn hooks(&self) -> Option<Arc<TestHooks>> {
        self.test_hooks.lock().ok().and_then(|h| h.clone())
    }

    /// Tests: run tools batches through a stand-in session.
    #[cfg(test)]
    pub(crate) fn set_test_hooks(&self, h: Option<TestHooks>) {
        if let Ok(mut x) = self.test_hooks.lock() {
            *x = h.map(Arc::new);
        }
    }

    async fn ready_for_tools(&self, sandbox: &SandboxManager, id: &str) -> std::result::Result<(String, String, PathBuf), String> {
        #[cfg(test)]
        if let Some(h) = self.hooks() {
            return (h.ready)().map(|_| ("http://127.0.0.1:1".to_string(), "2.1.345 (Claude Code)".to_string(), PathBuf::from("claude")));
        }
        self.tools_ready(sandbox, id).await
    }

    /// One agent-tools session. `or`: the system prompt, the box server URL
    /// and the turn cap, for a run on the OpenRouter backend (the same box
    /// server and tools; Claude Code's argv carries the same three).
    #[allow(clippy::too_many_arguments)]
    async fn run_tools_session(&self, bin: &Path, args: &[String], cwd: &Path, prompt: &str, tok: &super::boxtool::BoxToken, out_skills: &Path, todo: &[&Vein], n: usize, secs: u64, tx: &tokio::sync::mpsc::UnboundedSender<super::claude_code::StreamEvent>, or: (&str, &str, usize)) -> super::claude_code::SessionEnd {
        #[cfg(test)]
        if let Some(h) = self.hooks() {
            let _ = (bin, args, cwd, tx, secs, or);
            return (h.run)(TestSession { token: tok.token().to_string(), prompt: prompt.to_string(), out_skills: out_skills.to_path_buf(), todo: todo.iter().map(|v| v.path.clone()).collect(), n }).await;
        }
        let _ = (tok, out_skills, todo, n);
        if let Some(r) = super::openrouter::active() {
            let (system, url, turns) = or;
            return r.run_session(system, url, turns, prompt, secs, &self.stop, tx).await;
        }
        super::claude_code::run_session(bin, args, cwd, prompt, secs, &self.stop, tx).await
    }

    /// Fail loud: a tools batch failed. Stops the run (as a user stop does:
    /// mining ends, the box is torn down and what is saved stays saved),
    /// records the error in the status, and keeps only the veins whose new
    /// skill passed verify_check unchanged before the failure. Every other
    /// skill folder this batch wrote is removed, so the unfinished veins go
    /// back in the queue untouched (no partial skill, no status, nothing
    /// marked done or failed). Returns the veins kept.
    #[allow(clippy::too_many_arguments)]
    async fn tools_failed(&self, slug: &str, batch_id: &str, kind: ToolsFail, why: &str, out_skills: &Path, batch_before: &[String], batch: &[&Vein], proved: &std::collections::HashMap<String, u64>) -> Vec<String> {
        let mut kept_veins: Vec<String> = vec![];
        let mut kept: Vec<String> = vec![];
        let mut removed: Vec<String> = vec![];
        for n in skill_dirs(out_skills).into_iter().filter(|n| !batch_before.contains(n)) {
            let dir = out_skills.join(&n);
            let vein = std::fs::read_to_string(dir.join("SKILL.md")).ok().and_then(|md| meta(&parse_front(&md), "skillbridge-vein").map(|v| v.trim().trim_matches(|c| c == '"' || c == '\'').trim().to_string()));
            let in_batch = vein.as_ref().filter(|v| batch.iter().any(|b| &b.path == *v));
            match (in_batch, proved.get(&n)) {
                (Some(v), Some(fp)) if *fp == super::boxtool::skill_fingerprint(&dir) => {
                    if !kept_veins.contains(v) {
                        kept_veins.push(v.clone());
                    }
                    kept.push(n);
                }
                _ => {
                    let _ = std::fs::remove_dir_all(&dir);
                    removed.push(n);
                }
            }
        }
        let kept_veins: Vec<String> = batch.iter().filter(|b| kept_veins.contains(&b.path)).map(|b| b.path.clone()).collect();
        let msg = format!("{}: {}", kind.label(), clip_line(why, 300));
        self.stop.store(true, Ordering::SeqCst);
        self.ab_add(|a| a.tools_failed += 1);
        {
            let mut s = self.status.lock().await;
            s.last_error = Some(MinerError { kind: "tools_failed".into(), cause: kind.as_str().into(), message: msg.clone(), slug: slug.into(), batch: batch_id.into(), at_ms: crate::cartridge::now_ms() });
        }
        self.log(format!(
            "{slug}: AGENT TOOLS FAILED ({}) in batch {batch_id}: {msg}. The run stops here, with no fallback to the one-step path. {} vein(s) proved before the failure are kept{}; the other {} go back in the queue untouched{}.",
            kind.as_str(),
            kept_veins.len(),
            if kept.is_empty() { String::new() } else { format!(" ({})", kept.join(", ")) },
            batch.len() - kept_veins.len(),
            if removed.is_empty() { String::new() } else { format!(" (unproven drafts removed: {})", removed.join(", ")) }
        ))
        .await;
        kept_veins
    }

    /// Agent tools: one Claude Code session works the whole batch through
    /// `box_exec`. Returns how it ended and the veins it finished. A failure
    /// of the session or its tool server (start, MCP refused, crash, a time
    /// cap before any vein had a result) stops the run: BatchEnd::ToolsFailed
    /// with only the veins proved before it (see `tools_failed`). A partial
    /// batch (turn or time cap with some veins done) gets one more session
    /// for the veins left; after a second partial they count as done.
    #[allow(clippy::too_many_arguments)]
    async fn p2_session(&self, sandbox: &Arc<SandboxManager>, kernel: &Arc<Kernel>, id: &str, cart: &Path, session: &super::Session, out_skills: &Path, batch: &[&Vein], goal_for: &(dyn Fn(&[&Vein]) -> String + Sync), steps: &mut usize, budget: usize, batch_id: &str) -> (BatchEnd, Vec<String>) {
        use super::claude_code::{SessionEnd, StreamEvent};
        use super::taskroute as tr;
        let _ = kernel;
        let slug = session.slug.clone();
        let batch_before = skill_dirs(out_skills);
        let mut proved: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        let (base, version, bin) = match self.ready_for_tools(sandbox, id).await {
            Ok(x) => x,
            Err(why) => return (BatchEnd::ToolsFailed, self.tools_failed(&slug, batch_id, ToolsFail::StartFailed, &why, out_skills, &batch_before, batch, &proved).await),
        };
        let v2 = self.v2.load(Ordering::SeqCst);
        if v2 {
            if let Some(until) = tr::cooling(tr::strong_breaker()) {
                return (BatchEnd::Parked(until), vec![]);
            }
        }
        let system = coop::system_prompt_tools(cart, session);
        let model = std::env::var("SKILLBRIDGE_CLAUDE_MODEL").ok();
        let mode = self.mode_label().unwrap_or_else(|| "tools".into());
        let mut todo: Vec<&Vein> = batch.to_vec();
        let mut done: Vec<String> = vec![];
        let mut partials = 0usize;
        let mut cooled = false;
        let mut n = 0usize;
        loop {
            if self.stop.load(Ordering::SeqCst) || todo.is_empty() {
                return (BatchEnd::Done, done);
            }
            let left = budget.saturating_sub(*steps);
            if left == 0 {
                done.extend(todo.iter().map(|v| v.path.clone()));
                return (BatchEnd::Done, done);
            }
            n += 1;
            let before = skill_dirs(out_skills);
            let goal = goal_for(&todo);
            let tok = super::boxtool::open(super::boxtool::BoxCtx { sandbox: sandbox.clone(), box_id: id.to_string(), slug: slug.clone(), out_skills: out_skills.to_path_buf(), max_calls: TOOLS_MAX_TURNS.min(left) });
            let args = super::claude_code::session_args(&system, &tok.url(&base), TOOLS_MAX_TURNS, &version, model.as_deref());
            let cwd = std::env::temp_dir().join("skillbridge-p2").join(&tok.token()[..16]);
            let prompt = coop::goal_prompt(&goal);
            self.log(format!("{slug} · P2: agent session for {} vein(s) (up to {TOOLS_MAX_TURNS} turns, {} min)", todo.len(), TOOLS_BATCH_SECS / 60)).await;
            let step0 = *steps;
            let t0 = std::time::Instant::now();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamEvent>();
            let end: SessionEnd = {
                let url = tok.url(&base);
                let run = self.run_tools_session(&bin, &args, &cwd, &prompt, &tok, out_skills, &todo, n, TOOLS_BATCH_SECS, &tx, (&system, &url, TOOLS_MAX_TURNS));
                tokio::pin!(run);
                let mut tick = tokio::time::interval(Duration::from_secs(2));
                let mut last_extend = std::time::Instant::now();
                loop {
                    tokio::select! {
                        e = &mut run => break e,
                        Some(ev) = rx.recv() => self.session_event(&slug, ev).await,
                        _ = tick.tick() => {
                            self.status.lock().await.step = step0 + tok.calls();
                            if last_extend.elapsed() > Duration::from_secs(60) {
                                let _ = sandbox.extend(id, 10).await;
                                last_extend = std::time::Instant::now();
                            }
                        }
                    }
                }
            };
            drop(tx);
            while let Ok(ev) = rx.try_recv() {
                self.session_event(&slug, ev).await;
            }
            let _ = std::fs::remove_dir_all(&cwd);
            let calls = tok.calls();
            let dead = tok.dead();
            proved.extend(tok.proved());
            drop(tok); // closes the token: any later call gets 404
            *steps += calls;
            self.status.lock().await.step = *steps;
            let res: std::result::Result<usize, String> = if end.is_error { Err(if end.text.is_empty() { end.subtype.clone() } else { end.text.clone() }) } else { Ok(end.text.len()) };
            let model_name = if end.model.is_empty() { "claude-code".to_string() } else { end.model.clone() };
            tr::record_measured(&slug, tr::TaskKind::WetVein, tr::Tier::Strong, &model_name, system.len() + prompt.len(), &res, t0, &format!("session:{mode}"), &end.usage, end.turns);
            self.ab_add(|a| {
                a.steps += calls;
                a.claude_processes += 1;
                a.sessions += 1;
                a.turns += end.turns;
                a.usage.add(&end.usage);
            });
            let finished = veins_done_by_skills(out_skills, &before, &todo);
            if !end.text.is_empty() && end.subtype == "success" {
                if let Some((say, _, _)) = coop::parse_reply(&end.text) {
                    if !say.is_empty() {
                        self.log(format!("{slug} · P2: {}", say.chars().take(240).collect::<String>())).await;
                    }
                }
            }
            let fail = |k: ToolsFail, why: String| (k, why);
            let failed: Option<(ToolsFail, String)> = match session_verdict(&end, dead, finished.len()) {
                SessionVerdict::Stopped => {
                    done.extend(finished);
                    return (BatchEnd::Done, done);
                }
                SessionVerdict::Success => {
                    if v2 {
                        tr::close(tr::strong_breaker());
                    }
                    done.extend(todo.iter().map(|v| v.path.clone()));
                    return (BatchEnd::Done, done);
                }
                SessionVerdict::Partial => {
                    partials += 1;
                    done.extend(finished.iter().cloned());
                    todo.retain(|v| !finished.contains(&v.path));
                    self.log(format!("{slug} · P2: agent session hit its {} with {} vein(s) left{}", if end.subtype == "timeout" { "time cap" } else { "turn cap" }, todo.len(), if partials < 2 && !todo.is_empty() { "; one more session for them" } else { "; counting the batch done" })).await;
                    if partials >= 2 || todo.is_empty() {
                        done.extend(todo.iter().map(|v| v.path.clone()));
                        return (BatchEnd::Done, done);
                    }
                    None
                }
                SessionVerdict::Fail(k, why) => Some(fail(k, why)),
                SessionVerdict::Errored(e) => match tr::classify(&e) {
                    tr::ErrClass::Wall(ep) => {
                        done.extend(finished.iter().cloned());
                        if v2 {
                            let until = tr::cooling(tr::strong_breaker()).unwrap_or_else(|| tr::trip_wall(tr::strong_breaker(), ep));
                            self.log(format!("{slug} · P2: Claude is paused until its reset (in {} min); cheaper work carries on", until.saturating_sub(tr::now_s()) / 60)).await;
                            return (BatchEnd::Parked(until), done);
                        }
                        self.log(format!("{slug} · P2 error: {}", clip_line(&e, 240))).await;
                        return (BatchEnd::OutOfCredits, done);
                    }
                    tr::ErrClass::Transient if !cooled => {
                        cooled = true;
                        done.extend(finished.iter().cloned());
                        todo.retain(|v| !finished.contains(&v.path));
                        let until = tr::trip_transient(tr::strong_breaker());
                        self.log(format!("{slug} · P2 is still rate-limited; cooling {} s, then a new session for the veins left", until.saturating_sub(tr::now_s()))).await;
                        while tr::now_s() < until {
                            if self.stop.load(Ordering::SeqCst) {
                                return (BatchEnd::Done, done);
                            }
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                        tr::close(tr::strong_breaker());
                        None
                    }
                    _ if out_of_credits(&e) => {
                        done.extend(finished.iter().cloned());
                        self.log(format!("{slug} · P2 error: {}", clip_line(&e, 240))).await;
                        return (BatchEnd::OutOfCredits, done);
                    }
                    tr::ErrClass::Transient => Some(fail(ToolsFail::SessionCrashed, format!("still rate-limited after a cool-down: {e}"))),
                    _ => Some(fail(ToolsFail::SessionCrashed, e)),
                },
            };
            if let Some((k, why)) = failed {
                return (BatchEnd::ToolsFailed, self.tools_failed(&slug, batch_id, k, &why, out_skills, &batch_before, batch, &proved).await);
            }
        }
    }

    async fn session_event(&self, slug: &str, ev: super::claude_code::StreamEvent) {
        use super::claude_code::StreamEvent;
        match ev {
            StreamEvent::Text(t) => {
                let t = t.trim();
                // The final JSON is logged from the result line.
                if !t.is_empty() && coop::parse_reply(t).is_none() {
                    self.log(format!("{slug} · P2: {}", t.chars().take(240).collect::<String>())).await;
                }
            }
            StreamEvent::Retry { attempt, max, error } => self.log(format!("{slug} · P2: Claude is retrying ({error}, attempt {attempt}/{max})")).await,
            StreamEvent::Init { sb_connected: false, errors } => self.log(format!("{slug} · P2: the SkillBridge tool server didn't connect: {}", errors.join("; "))).await,
            _ => {}
        }
    }

    /// SkillBridge runs one skill's verify script itself and sets its status.
    /// Raises prove_start / prove_end on the agent event feed. Returns the
    /// status and whether the run left the box in doubt (the box stopped
    /// answering, or the verify outlived even the exec limit).
    ///
    /// `defer_box_errors`: when the box itself can't run the command (not
    /// the verify failing, the exec failing), return "box-error" and leave
    /// the skill untouched, so a batch can run it again in a fresh box.
    async fn verify_one(&self, sandbox: &SandboxManager, id: &str, dir: &Path, defer_box_errors: bool, gate: Option<&tokio::sync::Semaphore>) -> (String, bool) {
        use crate::agent_events::{AgentEvent, Kind};
        let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let front = std::fs::read_to_string(dir.join("SKILL.md")).map(|m| parse_front(&m)).ok();
        let shipped = front.as_ref().is_some_and(|f| meta(f, "skillbridge-verified") == Some("shipped"));
        let slug = front.as_ref().and_then(|f| meta(f, "skillbridge-cartridge")).unwrap_or("").to_string();
        if !shipped {
            AgentEvent::new(Kind::ProveStart).in_box(id, &slug).skill(&name).emit();
        }
        let (st, broken) = self.verify_one_inner(sandbox, id, dir, defer_box_errors, gate, None).await;
        if !shipped {
            AgentEvent::new(Kind::ProveEnd).in_box(id, &slug).skill(&name).ok(st == "pass").emit();
        }
        (st, broken)
    }

    /// `verify_one` (the same run, the same status rules), with bash's
    /// xtrace of the verify.sh written to a side file and returned in
    /// `trace`, so a failure can name the step that broke. verify.log and
    /// the status are exactly as untraced. Intent loop only.
    pub(super) async fn verify_one_traced(&self, sandbox: &SandboxManager, id: &str, dir: &Path, trace: &mut String) -> (String, bool) {
        use crate::agent_events::{AgentEvent, Kind};
        let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let front = std::fs::read_to_string(dir.join("SKILL.md")).map(|m| parse_front(&m)).ok();
        let shipped = front.as_ref().is_some_and(|f| meta(f, "skillbridge-verified") == Some("shipped"));
        let slug = front.as_ref().and_then(|f| meta(f, "skillbridge-cartridge")).unwrap_or("").to_string();
        if !shipped {
            AgentEvent::new(Kind::ProveStart).in_box(id, &slug).skill(&name).emit();
        }
        let (st, broken) = self.verify_one_inner(sandbox, id, dir, false, None, Some(trace)).await;
        if !shipped {
            AgentEvent::new(Kind::ProveEnd).in_box(id, &slug).skill(&name).ok(st == "pass").emit();
        }
        (st, broken)
    }

    async fn verify_one_inner(&self, sandbox: &SandboxManager, id: &str, dir: &Path, defer_box_errors: bool, gate: Option<&tokio::sync::Semaphore>, trace: Option<&mut String>) -> (String, bool) {
        // Fixtures a discrimination run swapped out (an interrupted run) come back first.
        if super::discrim::restore_fixtures(dir) {
            self.log(format!("{}: restored its input fixtures left swapped by an interrupted discrimination check", dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())).await;
        }
        let p = dir.join("SKILL.md");
        let Ok(md) = std::fs::read_to_string(&p) else { return ("fail".into(), false) };
        let mut f = parse_front(&md);
        if meta(&f, "skillbridge-verified") == Some("shipped") {
            return ("shipped".into(), false);
        }
        let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let byproduct_on = self.proven_scripts.load(Ordering::SeqCst);
        if byproduct_on {
            // A file under the byproduct's name with no valid header was not
            // written by a verify run: removed unless the skill's own scripts use it.
            if let Some(m) = remove_planted_byproduct(dir, &name) {
                self.log(m).await;
            }
        }
        let script = dir.join("scripts").join("verify.sh");
        // SAFETY pre-check (like trivial_script, before anything runs and
        // before the proof cache): a skill the static or injection scan flags
        // is quarantined, never proved, never served; its files are kept.
        let flagged = super::safety::precheck(dir);
        if !flagged.is_empty() {
            set_meta(&mut f, "skillbridge-verified", "quarantined");
            set_meta(&mut f, super::safety::QUARANTINE_KEY, &clip_line(&flagged.join(" | "), 600));
            for k in ["skillbridge-proof", "skillbridge-run", "skillbridge-fail", "skillbridge-fail-at"] {
                del_meta(&mut f, k);
            }
            let _ = std::fs::write(&p, render_front(&f));
            let _ = std::fs::remove_file(dir.join("assets").join(PROOF_FILE));
            let _ = std::fs::remove_file(dir.join("assets").join(PROOF_INTENTS_FILE));
            self.log(format!("{name}: QUARANTINED before prove: {}", clip_line(&flagged.join("; "), 300))).await;
            return ("quarantined".into(), false);
        }
        if meta(&f, super::safety::QUARANTINE_KEY).is_some() {
            // Clean now (its files changed): the quarantine reasons go, verify decides.
            del_meta(&mut f, super::safety::QUARANTINE_KEY);
        }
        // A skill already proven whose files and cartridge pin are the same
        // as at its last passing verify is not run again: its status, proof
        // and log stand as that verify left them. No record (first verify),
        // any change, or a different pin: the full verify runs.
        let pin = sandbox.pin(id).await;
        if trace.is_none() && status_of(&f) == "pass" {
            if let Some(pin) = &pin {
                if read_proof(dir).is_some_and(|p| p == proof_key(dir, pin)) {
                    eprintln!("miner: verify {name}: unchanged since its last passing verify (same files, same cartridge pin); not run again");
                    self.proof_skips.fetch_add(1, Ordering::SeqCst);
                    return ("pass".into(), false);
                }
            }
        }
        let run = run_check(dir);
        let mut broken = false;
        let mut tty = super::pty::skill_tty(meta(&f, super::pty::TTY_KEY), dir);
        let mut run_output = String::new();
        let claim = meta(&f, "skillbridge-needs").map(str::trim).filter(|n| !n.is_empty() && !n.to_lowercase().starts_with("reference")).map(String::from);
        let mut needs_check: Option<String> = None;
        let mut runtime_q: Vec<String> = vec![];
        let mut runtime_labels: Vec<String> = vec![];
        let (st, proof, note) = if let Ok(src) = std::fs::read_to_string(&script) {
            if let Err(why) = &run {
                ("fail", None, why.clone())
            } else if trivial_script(&src) {
                ("fail", None, TRIVIAL_VERIFY_NOTE.to_string())
            } else {
                let isolated = sandbox.get(id).await.map(|s| s.isolated).unwrap_or(false);
                let traced = trace.is_some();
                if traced {
                    let _ = std::fs::create_dir_all(dir.join("assets"));
                    let _ = std::fs::write(dir.join("assets").join(TRACE_ENV_FILE), TRACE_ENV);
                }
                let (vsecs, vexec) = box_verify_limits(sandbox, id).await;
                let cmd = if traced { verify_command_traced(&name, isolated, vsecs) } else { verify_command(&name, isolated, vsecs) };
                // CPU-heavy verifies (Ghidra) take turns across boxes so
                // none is starved of CPU against its limit (100 s unless the
                // run config sets verify_timeout_secs). The wait is before
                // the run: it never counts toward the limit.
                let turn = match gate {
                    Some(g) if heavy_skill(dir) => g.acquire().await.ok(),
                    _ => None,
                };
                let t0 = std::time::Instant::now();
                // A skill that drives a terminal program runs on a pty; a
                // plain run that stops for lack of a terminal is retried ONCE
                // on one, and that run decides (see `pty`).
                let mut res = match &tty {
                    Some(t) => {
                        self.log(format!("{name}: verify runs under a pseudo-terminal ({}; {} keystroke chunk(s))", t.why, t.keys.len())).await;
                        sandbox.exec_tty(id, &cmd, &t.keys, vexec).await
                    }
                    None => sandbox.exec_for(id, &cmd, vexec).await,
                };
                if tty.is_none() && res.as_ref().is_ok_and(|r| r.code != Some(0) && !r.timed_out && super::pty::no_tty_error(&r.output)) {
                    self.log(format!("{name}: its verify stopped for lack of a terminal; running it once more under a pseudo-terminal")).await;
                    let t = super::pty::TtyRun { keys: vec![], why: "retry after a no-terminal error".into() };
                    res = sandbox.exec_tty(id, &cmd, &t.keys, vexec).await;
                    tty = Some(t);
                }
                if let Ok(r) = &res {
                    run_output = r.output.clone();
                }
                if let Some(t) = trace {
                    // The side files never stay in the skill.
                    let tf = dir.join("assets").join(TRACE_FILE);
                    let raw = std::fs::read(&tf).unwrap_or_default();
                    *t = String::from_utf8_lossy(&raw[raw.len().saturating_sub(TRACE_MAX)..]).to_string();
                    let _ = std::fs::remove_file(&tf);
                    let _ = std::fs::remove_file(dir.join("assets").join(TRACE_ENV_FILE));
                }
                // The fence's runtime record (containers): files written
                // outside the allowed paths, and network attempts.
                let rec_file = dir.join("assets").join(super::safety::RECORD_FILE);
                let record = std::fs::read_to_string(&rec_file).unwrap_or_default();
                let _ = std::fs::remove_file(&rec_file);
                if let Ok(r) = &res {
                    let slug = meta(&f, "skillbridge-cartridge").unwrap_or("").to_string();
                    let cfg = super::runconfig::current(&slug);
                    let (q, labels) = super::safety::runtime_findings(&record, &r.output, &cfg.write_ok, cfg.net_declared());
                    runtime_q = q;
                    runtime_labels = labels;
                }
                match res {
                    Ok(r) => {
                        broken = r.timed_out;
                        let ms = t0.elapsed().as_millis();
                        eprintln!("miner: verify {name} took {ms} ms in box {id}{}{}", if turn.is_some() { " (heavy)" } else { "" }, if vsecs != VERIFY_SECS { format!(" (limit {vsecs} s from the run config)") } else { String::new() });
                        let _ = std::fs::create_dir_all(dir.join("assets"));
                        let _ = std::fs::write(dir.join("assets").join("verify.log"), &r.output);
                        let _ = std::fs::write(dir.join("assets").join(VERIFY_MS_FILE), ms.to_string());
                        if r.code == Some(0) && !r.timed_out {
                            let pr = if matches!(run, Ok(Some(_))) { "scripts/verify.sh ran scripts/run.sh: exit 0, run by SkillBridge (log: assets/verify.log)" } else { "scripts/verify.sh exit 0, run by SkillBridge (log: assets/verify.log); no run.sh yet" };
                            ("pass", Some(pr.to_string()), String::new())
                        } else {
                            let tail: Vec<&str> = r.output.lines().rev().filter(|l| !l.trim().is_empty()).take(2).collect();
                            let code = if r.timed_out { "timed out".to_string() } else { format!("exit {}", r.code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())) };
                            ("fail", None, clip_line(&format!("verify.sh {code}: {}", tail.into_iter().rev().collect::<Vec<_>>().join(" / ")), 220))
                        }
                    }
                    Err(_) if defer_box_errors => return ("box-error".into(), true),
                    Err(e) => {
                        broken = true;
                        ("fail", None, clip_line(&e.to_string(), 220))
                    }
                }
            }
        } else if let Some(n) = meta(&f, "skillbridge-needs").map(str::trim).filter(|n| !n.is_empty()) {
            if n.to_lowercase().starts_with("reference") {
                ("reference", None, String::new())
            } else {
                // NEEDS VERIFY: the claim is checked against this box, not
                // trusted. With no script there is nothing to run yet, so the
                // status stays needs; a claim the box plausibly meets is sent
                // back to be proved by the replay's gear check (once per skill).
                let gear = self.box_gear_for(sandbox, id, meta(&f, "skillbridge-cartridge").unwrap_or("")).await;
                let v = super::needsverify::classify(n, &gear);
                self.log(super::needsverify::log_line(&name, n, &gear, &v)).await;
                needs_check = Some(if v.decision == super::needsverify::Decision::Prove { format!("prove: {} (no proof run yet)", v.reason) } else { v.check_line() });
                ("needs", None, String::new())
            }
        } else {
            ("untested", None, String::new())
        };
        // A claimed skill whose real run failed only for lack of the gear it
        // claims is needs, with the evidence; any other fail stays a fail.
        let (st, proof, note) = match (&claim, st) {
            (Some(c), "fail") if !run_output.is_empty() => {
                let gear = self.box_gear_for(sandbox, id, meta(&f, "skillbridge-cartridge").unwrap_or("")).await;
                let v = super::needsverify::classify(c, &gear);
                match super::needsverify::gear_lack(&run_output).filter(|(class, _)| v.classes.contains(class)) {
                    Some((class, line)) => {
                        self.log(format!("{name}: needs claim \"{}\": its verify run failed for lack of {class} ({line}) → kept needs", clip_line(c, 160))).await;
                        needs_check = Some(format!("keep: the verify run failed for lack of {class}: {line}"));
                        ("needs", None, String::new())
                    }
                    None => {
                        needs_check = Some(format!("ran: the verify run failed for another reason ({})", clip_line(&note, 160)));
                        (st, proof, note)
                    }
                }
            }
            (Some(_), "pass") => {
                needs_check = Some("proved: the verify run passed despite the claim".into());
                (st, proof, note)
            }
            _ => (st, proof, note),
        };
        let was_fail = meta(&f, "skillbridge-fail").filter(|w| !w.trim().is_empty()).map(String::from);
        let was_fail_at = meta(&f, "skillbridge-fail-at").map(String::from);
        // What the run did outside its paths: sensitive writes quarantine
        // (whatever the exit code), the rest is a label.
        let (st, proof, note) = if runtime_q.is_empty() { (st, proof, note) } else { ("quarantined", None, String::new()) };
        // DISCRIMINATION gate: a verify that passed must fail against a
        // stubbed program and (for a skill that takes input) a changed input
        // fixture. One that still passes is demoted to fail.
        let mut discrim_summary: Option<String> = None;
        let mut discrim_inconclusive = false;
        let (st, proof, note) = if st == "pass" && !broken {
            let usage = match &run {
                Ok(Some(u)) => Some(u.clone()),
                _ => meta(&f, "skillbridge-run").map(String::from),
            };
            let slug = meta(&f, "skillbridge-cartridge").unwrap_or("").to_string();
            let turn = match gate {
                Some(g) if heavy_skill(dir) => g.acquire().await.ok(),
                _ => None,
            };
            let v = self.discrimination_gate(sandbox, id, dir, &name, &slug, usage.as_deref(), tty.as_ref()).await;
            drop(turn);
            if v.box_broken {
                broken = true;
            }
            discrim_summary = Some(v.summary.clone());
            match v.demote {
                Some(why) => {
                    self.log(format!("{name}: DEMOTED to fail: {why}")).await;
                    ("fail", None, clip_line(&why, 300))
                }
                None => {
                    if let Some(i) = &v.inconclusive {
                        discrim_inconclusive = true;
                        self.log(format!("{name}: discrimination check inconclusive ({}); the pass stands, no proof is cached", clip_line(i, 200))).await;
                    }
                    (st, proof, note)
                }
            }
        } else {
            (st, proof, note)
        };
        match &discrim_summary {
            Some(sm) => set_meta(&mut f, super::discrim::DISCRIM_KEY, &clip_line(sm, 400)),
            None => del_meta(&mut f, super::discrim::DISCRIM_KEY),
        }
        if runtime_q.is_empty() {
            del_meta(&mut f, super::safety::QUARANTINE_KEY);
        } else {
            set_meta(&mut f, super::safety::QUARANTINE_KEY, &clip_line(&runtime_q.join(" | "), 600));
            self.log(format!("{name}: QUARANTINED by its verify run: {}", runtime_q.join("; "))).await;
        }
        if runtime_labels.is_empty() {
            del_meta(&mut f, super::safety::TOUCHED_KEY);
        } else {
            set_meta(&mut f, super::safety::TOUCHED_KEY, &clip_line(&runtime_labels.join(" | "), 300));
        }
        match &needs_check {
            Some(c) => set_meta(&mut f, super::needsverify::CHECK_KEY, &clip_line(c, 300)),
            None if claim.is_none() => del_meta(&mut f, super::needsverify::CHECK_KEY),
            None => {}
        }
        set_meta(&mut f, "skillbridge-verified", st);
        match (&run, st) {
            (Ok(Some(u)), "pass") => set_meta(&mut f, "skillbridge-run", u),
            _ => del_meta(&mut f, "skillbridge-run"),
        }
        match proof {
            Some(pr) => set_meta(&mut f, "skillbridge-proof", &pr),
            None => del_meta(&mut f, "skillbridge-proof"),
        }
        if st == "fail" {
            set_meta(&mut f, "skillbridge-fail", &note);
            set_meta(&mut f, "skillbridge-fail-at", &crate::cartridge::now_ms().to_string());
            snapshot_failure(dir);
        } else {
            del_meta(&mut f, "skillbridge-fail");
            del_meta(&mut f, "skillbridge-fail-at");
            if st == "pass" {
                if let Some(why) = was_fail {
                    set_meta(&mut f, "skillbridge-last-fail", &why);
                    if let Some(at) = was_fail_at {
                        set_meta(&mut f, "skillbridge-last-fail-at", &at);
                    }
                }
            }
        }
        let _ = std::fs::write(&p, render_front(&f));
        if byproduct_on {
            let keys: Vec<String> = sandbox.get(id).await.map(|x| x.spec.keys.iter().filter_map(|k| crate::secrets::api_key(k)).collect()).unwrap_or_default();
            let slug = meta(&f, "skillbridge-cartridge").unwrap_or("").to_string();
            if let Some(m) = write_byproduct(dir, &name, &slug, st, &keys) {
                self.log(m).await;
            }
        }
        // Record what this passing verify proved (the skill's files and the
        // cartridge pin), so an unchanged skill isn't verified again.
        match (st, &pin) {
            ("pass", Some(pin)) if !broken && !discrim_inconclusive => {
                let _ = std::fs::create_dir_all(dir.join("assets"));
                let _ = std::fs::write(dir.join("assets").join(PROOF_FILE), proof_key(dir, pin));
                record_proof_intents(dir);
            }
            _ => {
                let _ = std::fs::remove_file(dir.join("assets").join(PROOF_FILE));
                let _ = std::fs::remove_file(dir.join("assets").join(PROOF_INTENTS_FILE));
            }
        }
        (st.to_string(), broken)
    }

    /// The discrimination check for a skill whose verify just passed in box
    /// `id` (see `discrim`): the verify again with the cartridge's programs
    /// stubbed (silent exit 3, then junk exit 0), then, for a skill that takes
    /// input, with its input fixtures changed. Any of these passing demotes it.
    /// Writes assets/discrim.log; never touches the skill's status itself.
    /// What box `id` of cartridge `slug` provides, for needs claims (see `needsverify`).
    async fn box_gear_for(&self, sandbox: &SandboxManager, id: &str, slug: &str) -> super::needsverify::BoxGear {
        let cfg = super::runconfig::current(slug);
        let secrets = sandbox.get(id).await.map(|s| s.spec.secrets).unwrap_or_default();
        super::needsverify::box_gear(&cfg, &secrets, Some(&sandbox.cache_dir(slug).join("files")))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn discrimination_gate(&self, sandbox: &SandboxManager, id: &str, dir: &Path, name: &str, slug: &str, usage: Option<&str>, tty: Option<&super::pty::TtyRun>) -> super::discrim::Verdict {
        use super::discrim::*;
        // The stubbed and changed-fixture runs go exactly as the passing run
        // went: on a pty (with the same keys) when it did, so a stub can't
        // "fail" for lack of a terminal instead of for the stub.
        // Same limit as the passing run (the cartridge's verify limit).
        let (vsecs, vexec) = box_verify_limits(sandbox, id).await;
        let run = |cmd: String| async move {
            match tty {
                Some(t) => sandbox.exec_tty(id, &cmd, &t.keys, vexec).await,
                None => sandbox.exec_for(id, &cmd, vexec).await,
            }
        };
        let isolated = sandbox.get(id).await.map(|s| s.isolated).unwrap_or(false);
        let cart = sandbox.coop_context(id).await.ok().map(|(c, _)| c);
        let cfg = super::runconfig::current(slug);
        let bins = cart.as_deref().map(|c| stub_bins(c, &cfg.stub_bins)).unwrap_or_default();
        let used = bins_used(dir, &bins);
        let rec = dir.join("assets").join(super::safety::RECORD_FILE);
        let mut v = Verdict::default();
        let mut parts: Vec<String> = vec![];
        let mut log = format!("SkillBridge discrimination check ({DISCRIM_VERSION}) for {name}\nprograms declared: {}\nused by its scripts: {}\n", if bins.is_empty() { "none".into() } else { bins.join(", ") }, if used.is_empty() { "none".into() } else { used.join(", ") });
        if used.is_empty() {
            parts.push(if bins.is_empty() { "stub: n/a (the cartridge declares no program)".into() } else { "stub: n/a (its scripts don't run the cartridge's program)".into() });
        } else {
            v.stub_applies = true;
            let mut words = vec![];
            for stub in [Stub::Silent, Stub::Junk] {
                let r = run(verify_command_stubbed(name, isolated, &bins, stub, vsecs)).await.map_err(|e| e.to_string());
                let _ = std::fs::remove_file(&rec);
                if r.is_err() {
                    v.box_broken = true;
                }
                let p = probe_from(stub.tag(), &r);
                log.push_str(&format!("{}: {} {}\n", stub.tag(), outcome_word(&p), p.tail));
                words.push(format!("{} {}", stub.tag(), outcome_word(&p)));
                if p.passed && v.demote.is_none() {
                    v.demote = Some(format!("{REASON_PREFIX}: it still passes with `{}` replaced by {}", used.join("`, `"), stub.label()));
                    v.by = Some("stub");
                }
                v.probes.push(p);
            }
            parts.push(format!("stub ({}): {}", used.join(","), words.join("; ")));
        }
        if !takes_input(usage) {
            parts.push("fixture: skipped (input-free: its run usage declares no <input>)".into());
        } else {
            let fx = fixtures_used(dir, &fixtures(dir));
            if fx.is_empty() {
                parts.push("fixture: skipped (no input fixture under assets/ that its scripts use)".into());
            } else if v.demote.is_some() {
                parts.push("fixture: not run (already demoted)".into());
            } else {
                v.fixture_applies = true;
                match swap_fixtures(dir, &fx) {
                    Ok(_) => {
                        let r = run(verify_command(name, isolated, vsecs)).await.map_err(|e| e.to_string());
                        restore_fixtures(dir);
                        let _ = std::fs::remove_file(&rec);
                        if r.is_err() {
                            v.box_broken = true;
                        }
                        let p = probe_from("fixture", &r);
                        let shown: Vec<String> = fx.iter().take(3).map(|f| format!("assets/{f}")).collect();
                        let more = if fx.len() > 3 { format!(" +{}", fx.len() - 3) } else { String::new() };
                        log.push_str(&format!("fixture ({}{more} changed): {} {}\n", shown.join(", "), outcome_word(&p), p.tail));
                        parts.push(format!("fixture ({} file{}): {}", fx.len(), if fx.len() == 1 { "" } else { "s" }, outcome_word(&p)));
                        if p.passed {
                            v.demote = Some(format!("{REASON_PREFIX}: it still passes with its input fixture{} changed ({}{more})", if fx.len() == 1 { "" } else { "s" }, shown.join(", ")));
                            v.by = Some("fixture");
                        }
                        v.probes.push(p);
                    }
                    Err(e) => {
                        restore_fixtures(dir);
                        v.inconclusive = Some(format!("fixture: couldn't swap the fixtures ({e})"));
                        parts.push("fixture: inconclusive (couldn't swap the fixtures)".into());
                    }
                }
            }
        }
        if v.demote.is_none() && v.inconclusive.is_none() {
            v.inconclusive = v.probes.iter().find_map(|p| p.inconclusive.clone());
        }
        v.summary = format!("{DISCRIM_VERSION}: {}{}", match (&v.demote, &v.inconclusive) {
            (Some(_), _) => "DEMOTED; ",
            (None, Some(_)) => "inconclusive; ",
            _ => "",
        }, parts.join("; "));
        if let Some(d) = &v.demote {
            log.push_str(&format!("result: {d}\n"));
        } else {
            log.push_str(&format!("result: {}\n", if v.inconclusive.is_some() { "inconclusive, the pass stands (no proof cached)" } else { "discriminates (or nothing to check)" }));
        }
        let _ = std::fs::create_dir_all(dir.join("assets"));
        let _ = std::fs::write(dir.join("assets").join(DISCRIM_LOG), log);
        v
    }

    /// Verify several skills; returns a one-line tally. (Mining's batches:
    /// the box is never swapped here.)
    async fn verify_all(&self, sandbox: &SandboxManager, id: &str, out_skills: &Path, names: &[String]) -> String {
        let mut c: std::collections::BTreeMap<String, usize> = Default::default();
        for n in names {
            *c.entry(self.verify_one(sandbox, id, &out_skills.join(n), false, None).await.0).or_default() += 1;
        }
        tally(&c)
    }

    /// Verify one skill in a batch's warm box. Before it runs, a box that the
    /// last verify (or anything since) left broken is swapped for a fresh one,
    /// so the status a skill gets only ever comes from its own run in a
    /// working box. When the box itself fails under the skill (not the
    /// verify), the skill runs once more in a fresh box. "skipped": no box
    /// was left to run it in; the skill is untouched.
    async fn verify_warm_one(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, bx: &mut WarmBox, name: &str) -> String {
        if bx.lease.is_none() {
            return self.verify_one(sandbox, &bx.id, &bx.out_skills.join(name), false, None).await.0;
        }
        if bx.dead {
            return "skipped".into();
        }
        if bx.suspect || (!bx.fresh && !sandbox.healthy(&bx.id).await) {
            let why = if bx.suspect { "the last verify left the box in doubt" } else { "the box stopped answering its health check" };
            if !self.recycle(sandbox, manager, bx, why).await {
                return "skipped".into();
            }
        }
        bx.fresh = false;
        let gate = bx.gate.clone();
        let (st, broken) = self.verify_one(sandbox, &bx.id, &bx.out_skills.join(name), true, gate.as_deref()).await;
        if st != "box-error" {
            bx.suspect = broken;
            return st;
        }
        if !self.recycle(sandbox, manager, bx, &format!("the box failed while running {name}'s verify")).await {
            return "skipped".into();
        }
        bx.fresh = false;
        let (st, broken) = self.verify_one(sandbox, &bx.id, &bx.out_skills.join(name), false, gate.as_deref()).await;
        bx.suspect = broken;
        st
    }

    /// `verify_all` for a batch's warm box.
    async fn verify_warm(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, bx: &mut WarmBox, names: &[String]) -> String {
        let mut c: std::collections::BTreeMap<String, usize> = Default::default();
        for n in names {
            *c.entry(self.verify_warm_one(sandbox, manager, bx, n).await).or_default() += 1;
        }
        tally(&c)
    }

    /// Swap the batch's box for a fresh one: set its skills aside, eject it,
    /// start a new box of the same cartridge (Quick Load brings the gear
    /// back) and move the skills into it. One box at a time: the old box is
    /// gone before the new one starts. False when the batch has no box left
    /// (the skills then stay in the hold folder until the batch copies them
    /// back to the library).
    async fn recycle(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, bx: &mut WarmBox, why: &str) -> bool {
        let Some(lease) = bx.lease.clone() else { return false };
        let slug = format!("{}{}", bx.session.slug, bx.tag);
        let cart_slug = bx.session.slug.clone();
        if bx.recycled >= MAX_RECYCLES {
            self.log(format!("{slug}: {why}, and the box has already been replaced {MAX_RECYCLES} times in this batch; stopping. The skills not run yet keep their status.")).await;
            bx.dead = true;
            return false;
        }
        self.log(format!("{slug}: {why}; ejecting box {} and starting a fresh one for the rest", bx.id)).await;
        let hold = hold_dir(manager.root(), &bx.id);
        let _ = std::fs::remove_dir_all(&hold);
        if let Some(p) = hold.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        if !super::move_dir(&bx.out_skills, &hold) {
            self.log(format!("{slug}: couldn't set the skills aside to swap the box; stopping here")).await;
            bx.dead = true;
            return false;
        }
        bx.out_skills = hold.clone();
        let _ = sandbox.eject(&bx.id, false, "replaced: a verify left it broken").await;
        bx.recycled += 1;
        let started = if bx.shared { sandbox.start_job_shared(manager, &cart_slug, BoxOwner::Miner, &lease).await } else { sandbox.start_job(manager, &cart_slug, BoxOwner::Miner, &lease).await };
        let s = match started {
            Ok(s) => s,
            Err(e) => {
                self.log(format!("{slug}: the fresh box didn't start ({e}); stopping. The skills not run yet keep their status.")).await;
                bx.dead = true;
                return false;
            }
        };
        let fresh = async {
            let (cart, session) = sandbox.coop_context(&s.id).await.ok()?;
            let skills = sandbox.out_dir(&s.id).await?.join("skills");
            let _ = std::fs::remove_dir_all(&skills);
            super::move_dir(&hold, &skills).then_some((cart, session, skills))
        };
        match fresh.await {
            Some((cart, session, skills)) => {
                bx.id = s.id;
                bx.cart = cart;
                bx.session = session;
                bx.out_skills = skills;
                bx.fresh = true;
                bx.suspect = false;
                {
                    let mut st = self.status.lock().await;
                    if st.workers <= 1 {
                        st.session_id = Some(bx.id.clone());
                    }
                }
                true
            }
            None => {
                self.log(format!("{slug}: couldn't move the skills into the fresh box; stopping")).await;
                let _ = sandbox.eject(&s.id, false, "replaced: setup failed").await;
                bx.dead = true;
                false
            }
        }
    }

    /// Send every unproven skill in the box's skills folder back to P2 for a
    /// verify script, then run the scripts. Returns how many it proved.
    async fn prove_dir(&self, sandbox: &Arc<SandboxManager>, kernel: &Arc<Kernel>, manager: &WorkspaceManager, bx: &mut WarmBox, p2: bool, ground: Option<&Grounder>) -> usize {
        let slug = bx.session.slug.clone();
        let out_skills = bx.out_skills.clone();
        let unproven: Vec<String> = std::fs::read_dir(&out_skills)
            .map(|r| r.flatten().filter(|e| e.path().join("SKILL.md").is_file()).map(|e| e.file_name().to_string_lossy().to_string()).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .filter(|n| std::fs::read_to_string(out_skills.join(n).join("SKILL.md")).map(|m| status_of(&parse_front(&m)) == "untested").unwrap_or(false))
            .collect();
        let is_dry = |n: &String| std::fs::read_to_string(out_skills.join(n).join("SKILL.md")).map(|m| kind_of(&parse_front(&m)) == "dry").unwrap_or(false);
        let mut unproven = unproven;
        unproven.sort_by_key(|n| (!is_dry(n), n.clone()));
        if unproven.is_empty() {
            return 0;
        }
        self.phase("proving").await;
        self.log(format!("{slug}: proving {} skills that have no proof yet", unproven.len())).await;
        // SkillBridge first: a dry skill must pass grounding, and a skill that
        // already has scripts is run as is. Only what's left needs P2.
        // (Grounding reads paths in this box, so it runs before any verify
        // could swap the box.)
        let mut rejected = 0;
        if let Some(g) = ground {
            for n in unproven.iter().filter(|n| is_dry(n)) {
                let p = out_skills.join(n).join("SKILL.md");
                let md = std::fs::read_to_string(&p).unwrap_or_default();
                if let Err(why) = g.check_skill(&md, Some(&out_skills.join(n))) {
                    mark_fail(&p, &format!("grounding: {why}"));
                    rejected += 1;
                }
            }
        }
        let scripted: Vec<String> = unproven
            .iter()
            .filter(|n| out_skills.join(n).join("scripts").join("verify.sh").is_file() || std::fs::read_to_string(out_skills.join(n).join("SKILL.md")).is_ok_and(|m| meta(&parse_front(&m), "skillbridge-needs").is_some()))
            .filter(|n| std::fs::read_to_string(out_skills.join(n).join("SKILL.md")).is_ok_and(|m| status_of(&parse_front(&m)) == "untested"))
            .cloned()
            .collect();
        if !scripted.is_empty() || rejected > 0 {
            if scripted.len() > 1 && bx.lease.is_some() {
                self.log(format!("{slug}: running {} verify scripts in one box (reset between skills)", scripted.len())).await;
            }
            let tally = self.verify_warm(sandbox, manager, bx, &scripted).await;
            self.log(format!("{slug}: SkillBridge ran the skills that already had scripts: {tally}{}", if rejected > 0 { format!("; grounding rejected {rejected} dry skill(s)") } else { String::new() })).await;
        }
        let unproven: Vec<String> = unproven.into_iter().filter(|n| std::fs::read_to_string(bx.out_skills.join(n).join("SKILL.md")).is_ok_and(|m| status_of(&parse_front(&m)) == "untested")).collect();
        if unproven.is_empty() || !p2 || bx.dead {
            return unproven_count_proved(&bx.out_skills, &scripted);
        }
        {
            let mut s = self.status.lock().await;
            s.veins_total = unproven.len();
            s.veins_done = 0;
        }
        let mut steps = 0usize;
        let mut proved = 0;
        let batches = unproven.len().div_ceil(PROVE_BATCH);
        for (bi, batch) in unproven.chunks(PROVE_BATCH).enumerate() {
            if self.stop.load(Ordering::SeqCst) || steps >= MAX_PROVE_STEPS || bx.dead {
                break;
            }
            let goal = format!("{PROVE_RULES}\n\nProve batch {} of {batches}. Skills: {}", bi + 1, batch.join(", "));
            let (id, cart, session) = (bx.id.clone(), bx.cart.clone(), bx.session.clone());
            let or_label = format!("fix: {}", goal.rsplit("Skills: ").next().unwrap_or("").chars().take(160).collect::<String>());
            self.or_label(&or_label);
            let end = self.p2_batch(sandbox, kernel, &id, &cart, &session, &goal, PROVE_STEPS, &mut steps).await;
            self.or_log(&slug, &or_label).await;
            // P2 worked in the box: check it before trusting it with a verify.
            bx.fresh = false;
            let tally = self.verify_warm(sandbox, manager, bx, batch).await;
            self.log(format!("{slug}: prove batch {} checked by SkillBridge: {tally}", bi + 1)).await;
            proved += batch.iter().filter(|n| std::fs::read_to_string(bx.out_skills.join(n).join("SKILL.md")).map(|m| status_of(&parse_front(&m)) == "pass").unwrap_or(false)).count();
            self.status.lock().await.veins_done = ((bi + 1) * PROVE_BATCH).min(unproven.len());
            match end {
                BatchEnd::OutOfCredits => {
                    self.log(format!("{slug}: P2 ran out of Claude usage while proving. What's proven is saved; PROVE again once your usage resets.")).await;
                    break;
                }
                BatchEnd::NoModel => break,
                _ => {}
            }
        }
        proved
    }

    /// Refuse to start a run whose declared run config is missing or broken
    /// (see `runconfig::load`): the error goes in the log and on the miner
    /// card, and no box is started.
    async fn run_config_gate(&self, root: &Path, slug: &str) -> Result<()> {
        match super::runconfig::load(root, slug) {
            Ok(_) => Ok(()),
            Err(msg) => {
                let cause = if msg.starts_with("RUN CONFIG MISSING") {
                    "missing"
                } else if msg.starts_with("RUN CONFIG UNPARSABLE") {
                    "unparsable"
                } else {
                    "bad_name"
                };
                self.log(format!("{slug}: {msg}")).await;
                self.status.lock().await.last_error = Some(MinerError { kind: "run_config".into(), cause: cause.into(), message: msg.clone(), slug: slug.into(), batch: format!("{slug}/start"), at_ms: crate::cartridge::now_ms() });
                Err(Error::Other(msg))
            }
        }
    }

    /// Boot one box of a batch (shared save cache when the batch runs in
    /// several) and wait for it to be ready. The box lives as long as
    /// `lease`.
    /// SAFETY, once a mining/verify box's install step is done: it loses its
    /// network (unless its run config declares the need), and only the host
    /// services the box recipe declares are relayed in. Fail loud: a box that
    /// can't be locked down is not used.
    async fn lock_down(&self, sandbox: &SandboxManager, id: &str, slug: &str, log: bool) -> Result<()> {
        let cfg = match super::runconfig::root() {
            Some(r) => super::runconfig::load(&r, slug).map_err(Error::Other)?,
            None => super::runconfig::RunConfig::default(),
        };
        if cfg.net_declared() {
            if log {
                self.log(format!("{slug}: box keeps its network: the run config declares it ({})", if cfg.net_allow.is_empty() { "mine_network".to_string() } else { cfg.net_allow.join(", ") })).await;
            }
        } else {
            match sandbox.seal_network(id).await {
                Ok(had) => {
                    if log && had {
                        self.log(format!("{slug}: box is off the network for mining and verify (no keys either)")).await;
                    }
                }
                Err(e) => return Err(Error::Other(format!("couldn't take the mining box off the network ({e}); not mining in it. Declare mine_network = true in the run config to mine with network"))),
            }
        }
        for h in &cfg.host_service {
            sandbox.start_box_relay(id, h.port).await.map_err(|e| Error::Other(format!("host service {}: {e}", h.name)))?;
            if log {
                self.log(format!("{slug}: host service {} relayed into the box on 127.0.0.1:{} (the only host port it can reach)", h.name, h.port)).await;
            }
        }
        Ok(())
    }

    async fn start_worker_box(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, slug: &str, lease: BoxLease, shared: bool, tag: &str) -> Result<WarmBox> {
        // The batch's host-service relays (started once per batch, see run_batch).
        let mounts: Vec<(PathBuf, String)> = self.host_mounts.lock().map(|m| m.clone()).unwrap_or_default();
        let s = if shared { sandbox.start_job_shared_with_mounts(manager, slug, BoxOwner::Miner, &lease, &mounts).await? } else { sandbox.start_job_with_mounts(manager, slug, BoxOwner::Miner, &lease, &mounts).await? };
        let id = s.id;
        for _ in 0..600 {
            match sandbox.list().await.into_iter().find(|x| x.id == id) {
                Some(c) if c.status == SessionStatus::Running && c.play.setup_status != "running" => {
                    if c.play.setup_status == "failed" {
                        self.log(format!("{}{tag}: install step failed; testing from the files", c.slug)).await;
                    }
                    break;
                }
                Some(c) if c.status == SessionStatus::Failed => return Err(Error::Other("the box failed to start".into())),
                None => return Err(Error::Other("the box went away".into())),
                _ => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        }
        let (cart, session) = sandbox.coop_context(&id).await?;
        self.lock_down(sandbox, &id, slug, false).await?;
        let out_skills = sandbox.out_dir(&id).await.ok_or_else(|| Error::Other("no /out".into()))?.join("skills");
        std::fs::create_dir_all(&out_skills)?;
        Ok(WarmBox { id, cart, session, out_skills, lease: Some(lease), recycled: 0, fresh: true, suspect: false, dead: false, shared, tag: tag.to_string(), gate: None })
    }

    /// Show the batch's live boxes in the Miner status.
    async fn show_boxes(&self, pool: &Pool, k: usize, id: Option<String>) {
        let ids: Vec<String> = {
            let mut b = pool.boxes.lock().unwrap();
            if b.len() <= k {
                b.resize(k + 1, None);
            }
            b[k] = id;
            b.iter().flatten().cloned().collect()
        };
        let mut s = self.status.lock().await;
        s.session_id = ids.first().cloned();
        s.session_ids = ids;
    }

    /// A prove or retest batch of one cartridge: work out its queue, pick
    /// the box count, run the workers (each its own box, pulling the next
    /// skill until the queue is empty) and report. Every skill's status
    /// comes only from its own verify in its own box.
    #[allow(clippy::too_many_arguments)]
    async fn run_batch(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, slug: &str, kind: BatchKind, names: &[String], p2: bool, requested: Option<usize>, lease: BoxLease) -> Result<usize> {
        // SAFETY: this batch's boxes reach only the host services their box
        // recipe declares (relays live as long as the batch).
        let cfg = super::runconfig::load(manager.root(), slug).map_err(Error::Other)?;
        let _relays = super::hostsvc::start(slug, &cfg.host_service).map_err(|e| Error::Other(format!("host service relay: {e}")))?;
        if let Ok(mut m) = self.host_mounts.lock() {
            *m = _relays.iter().map(|g| g.mount()).collect();
        }
        let root = manager.root().to_path_buf();
        let lib = root.join(lib_dir()).join(SKILLS);
        let todo: Vec<String> = match kind {
            BatchKind::Retest => names.to_vec(),
            BatchKind::Prove => library(&root).into_iter().filter(|k| k.slug == slug && k.status == "untested").map(|k| k.name).collect(),
        };
        let info = sandbox.parallel_info(manager, slug).await?;
        let pick = pick_workers(todo.len(), &info, max_boxes(), requested);
        let shared = pick.workers > 1;
        let gate = Arc::new(tokio::sync::Semaphore::new(heavy_limit(&info)));
        {
            let mut s = self.status.lock().await;
            s.workers = pick.workers;
            s.skills_found = todo.len();
            s.veins_total = todo.len();
            s.veins_done = 0;
        }
        if kind == BatchKind::Prove && todo.is_empty() {
            self.log(format!("{slug}: proved 0 of 0 skills (nothing unproven)")).await;
            return Ok(0);
        }
        self.log(format!("{slug}: inserting cartridge")).await;
        let tag0 = if shared { " [box 1]" } else { "" };
        let first = self.start_worker_box(sandbox, manager, slug, lease, shared, tag0).await?;

        // The queue. Prove grounds the dry skills first (no model), in the
        // first box, before any verify could swap it.
        let items: Vec<Item> = match kind {
            BatchKind::Retest => {
                self.phase("testing").await;
                if pick.workers > 1 {
                    self.log(format!("{slug}: re-testing {} skills in {} boxes in parallel ({})", todo.len(), pick.workers, pick.why)).await;
                } else if todo.len() > 1 {
                    self.log(format!("{slug}: re-testing {} skills in one box", todo.len())).await;
                }
                todo.iter().cloned().map(Item::Retest).collect()
            }
            BatchKind::Prove => {
                let help = sandbox.exec(&first.id, &dry_scan_script(&declared_bins(&first.cart))).await.map(|r| r.output).unwrap_or_default();
                let bins: Vec<String> = help.lines().filter_map(|l| l.strip_prefix("@@BIN ")).map(|b| b.trim().to_string()).collect();
                let g = Grounder::new(wet_skills(&root, slug, &first.out_skills), help, bins, first.cart.clone());
                let front = |n: &String| std::fs::read_to_string(lib.join(n).join("SKILL.md")).map(|m| parse_front(&m)).ok();
                let is_dry = |n: &String| front(n).is_some_and(|f| kind_of(&f) == "dry");
                let untested = |n: &String| front(n).is_some_and(|f| status_of(&f) == "untested");
                let mut order = todo.clone();
                order.sort_by_key(|n| (!is_dry(n), n.clone()));
                self.phase("proving").await;
                self.log(format!("{slug}: proving {} skills that have no proof yet", order.len())).await;
                let mut rejected = 0;
                for n in order.iter().filter(|n| is_dry(n)) {
                    let p = lib.join(n).join("SKILL.md");
                    if let Err(why) = g.check_skill(&std::fs::read_to_string(&p).unwrap_or_default(), Some(&lib.join(n))) {
                        mark_fail(&p, &format!("grounding: {why}"));
                        rejected += 1;
                    }
                }
                if rejected > 0 {
                    self.log(format!("{slug}: grounding rejected {rejected} dry skill(s)")).await;
                }
                let scripted: Vec<String> = order
                    .iter()
                    .filter(|n| untested(n) && (lib.join(n).join("scripts").join("verify.sh").is_file() || front(n).is_some_and(|f| meta(&f, "skillbridge-needs").is_some())))
                    .cloned()
                    .collect();
                let rest: Vec<String> = order.iter().filter(|n| untested(n) && !scripted.contains(n)).cloned().collect();
                if !scripted.is_empty() {
                    self.log(format!(
                        "{slug}: running {} verify scripts {}",
                        scripted.len(),
                        if pick.workers > 1 { format!("in {} boxes in parallel ({}; reset between skills)", pick.workers, pick.why) } else { "in one box (reset between skills)".into() }
                    ))
                    .await;
                }
                let mut v: Vec<Item> = scripted.into_iter().map(Item::Verify).collect();
                if p2 {
                    let batches = rest.len().div_ceil(PROVE_BATCH);
                    v.extend(rest.chunks(PROVE_BATCH).enumerate().map(|(i, b)| Item::ProveP2(b.to_vec(), i + 1, batches)));
                }
                v
            }
        };
        let workers = pick.workers.min(items.len()).max(1);
        let pool = Pool {
            slug: slug.to_string(),
            kind,
            p2,
            shared,
            workers,
            queue: std::sync::Mutex::new(items.into()),
            p2_stopped: AtomicBool::new(false),
            halt: AtomicBool::new(false),
            error: std::sync::Mutex::new(None),
            done: AtomicUsize::new(0),
            steps: AtomicUsize::new(0),
            recycled: AtomicUsize::new(0),
            limit_skipped: std::sync::Mutex::new(vec![]),
            tally: std::sync::Mutex::new(Default::default()),
            boxes: std::sync::Mutex::new(vec![]),
            gate,
        };
        if workers > 1 {
            self.log(format!("{slug}: at most {} CPU-heavy verify(s) at once (verifies that took {}+ s last time)", heavy_limit(&info), heavy_secs())).await;
        }
        let mut first = Some(first);
        let futs: Vec<_> = (0..workers).map(|k| self.worker(sandbox, manager, kernel, &pool, k, if k == 0 { first.take() } else { None })).collect();
        join_all(futs).await;

        let left = pool.left();
        if !left.is_empty() {
            let why = if self.stop.load(Ordering::SeqCst) {
                "stopped"
            } else if pool.p2_stopped.load(Ordering::SeqCst) {
                "P2 reached its usage limit"
            } else {
                "no box left"
            };
            self.log(format!("{slug}: {why}; {} skill(s) not run keep their status: {}", left.len(), left.iter().take(12).cloned().collect::<Vec<_>>().join(", "))).await;
        }
        let cut = pool.limit_skipped.lock().unwrap().clone();
        if !cut.is_empty() {
            self.log(format!("{slug}: P2's usage limit cut off {} skill(s) mid-run; they keep their old status: {}", cut.len(), cut.join(", "))).await;
        }
        let recycled = pool.recycled.load(Ordering::SeqCst);
        let note = match recycled {
            0 => String::new(),
            1 => " (a box was replaced once after a verify broke it)".into(),
            n => format!(" (boxes were replaced {n} times after verifies broke them)"),
        };
        let boxes = if workers > 1 { format!("{workers} boxes") } else { "one box".into() };
        let err = pool.error.lock().unwrap().take();
        // The cartridge's coverage report follows the statuses this batch
        // just wrote (in the library this job works on: the shadow in a
        // shadow re-test), instead of staying as the last mine left it.
        if let Some(c) = refresh_coverage_report(&root, slug) {
            self.log(format!("{slug}: coverage report refreshed: {}% (proven {}%) across {} items", c.score, c.proven_score, c.total)).await;
        }
        match kind {
            BatchKind::Retest => {
                let done = pool.done.load(Ordering::SeqCst);
                if todo.len() > 1 {
                    self.log(format!("{slug}: re-tested {done} of {} skills in {boxes}{note}", todo.len())).await;
                }
                match err {
                    Some(e) => Err(e),
                    None if pool.p2_stopped.load(Ordering::SeqCst) => Err(Error::Other("P2 ran out of Claude usage before it finished".into())),
                    None => Ok(done),
                }
            }
            BatchKind::Prove => {
                let proved = todo.iter().filter(|n| std::fs::read_to_string(lib.join(n).join("SKILL.md")).is_ok_and(|m| status_of(&parse_front(&m)) == "pass")).count();
                let tally = tally(&pool.tally.lock().unwrap());
                self.log(format!("{slug}: SkillBridge checked {tally}")).await;
                if pool.p2_stopped.load(Ordering::SeqCst) {
                    self.log(format!("{slug}: P2 ran out of Claude usage while proving. What's proven is saved; PROVE again once your usage resets.")).await;
                }
                self.log(format!("{slug}: proved {proved} of {} skills in {boxes}{note}", todo.len())).await;
                match err {
                    Some(e) => Err(e),
                    None => Ok(proved),
                }
            }
        }
    }

    /// One box of a batch: boot it (the first box comes ready), then pull
    /// skill after skill off the queue until it's empty, the batch stops,
    /// or the box can't be replaced any more. Ejects its box at the end. Its
    /// lease dies with it, so even if this returns early the reaper ejects
    /// its box.
    async fn worker(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, pool: &Pool, k: usize, first: Option<WarmBox>) {
        let slug = pool.slug.clone();
        let tag = if pool.workers > 1 { format!(" [box {}]", k + 1) } else { String::new() };
        let mut bx = match first {
            Some(b) => b,
            None => {
                if pool.queue.lock().unwrap().is_empty() || pool.halt.load(Ordering::SeqCst) || self.stop.load(Ordering::SeqCst) {
                    return;
                }
                match self.start_worker_box(sandbox, manager, &slug, BoxLease::new(), pool.shared, &tag).await {
                    Ok(b) => b,
                    Err(e) => {
                        self.log(format!("{slug}{tag}: this box didn't start ({e}); the other boxes carry on")).await;
                        return;
                    }
                }
            }
        };
        bx.gate = Some(pool.gate.clone());
        self.show_boxes(pool, k, Some(bx.id.clone())).await;
        loop {
            if self.stop.load(Ordering::SeqCst) || pool.halt.load(Ordering::SeqCst) || bx.dead {
                break;
            }
            let out_of_steps = pool.kind == BatchKind::Prove && pool.steps.load(Ordering::SeqCst) >= MAX_PROVE_STEPS && pool.queue.lock().unwrap().front().is_some_and(|i| i.needs_p2(pool.p2));
            if out_of_steps {
                break;
            }
            let Some(item) = pool.pop() else { break };
            if std::env::var("SKILLBRIDGE_TEST_WORKER_PANIC").is_ok_and(|v| item.names().contains(&v)) {
                panic!("test hook: worker panics on {}", item.names().join(","));
            }
            if let Err(e) = self.run_item(sandbox, manager, kernel, pool, &mut bx, &tag, item).await {
                pool.fail(e);
                break;
            }
            self.show_boxes(pool, k, (!bx.dead).then(|| bx.id.clone())).await;
        }
        pool.recycled.fetch_add(bx.recycled, Ordering::SeqCst);
        let save = !(pool.halt.load(Ordering::SeqCst) && pool.error.lock().unwrap().as_ref().is_some_and(|e| e.to_string().contains("isn't connected")));
        bx.finish(sandbox, manager, save, if pool.kind == BatchKind::Prove { "prove" } else { "retest" }).await;
        self.show_boxes(pool, k, None).await;
    }

    /// Run one queue item in this worker's box. Err: stop the whole batch.
    #[allow(clippy::too_many_arguments)]
    async fn run_item(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, pool: &Pool, bx: &mut WarmBox, tag: &str, item: Item) -> Result<()> {
        let slug = &pool.slug;
        let lib_root = manager.root().join(lib_dir()).join(SKILLS);
        // Copy the item's skills into this box, fresh from the library.
        let names = item.names();
        for n in &names {
            let work = bx.out_skills.join(n);
            let _ = std::fs::remove_dir_all(&work);
            copy_tree(&lib_root.join(safe(n)?), &work)?;
        }
        let copy_back = |bx: &WarmBox, n: &str| -> Result<()> {
            let work = bx.out_skills.join(n);
            if work.join("SKILL.md").is_file() {
                let lib = lib_root.join(n);
                let _ = std::fs::remove_dir_all(&lib);
                copy_tree(&work, &lib)?;
            }
            Ok(())
        };
        match item {
            Item::Retest(name) => {
                if pool.p2 {
                    let hint = self.hint.lock().unwrap().clone();
                    let goal = if hint.is_empty() {
                        format!("{PROVE_RULES}\n\nThe player edited /out/skills/{name}/SKILL.md in the Skill Workbench; follow its steps exactly as written. Skills: {name}{}", fix_notes(manager.root(), &name))
                    } else {
                        format!("{PROVE_RULES}\n\nFix and prove /out/skills/{name}. {hint} Skills: {name}{}", fix_notes(manager.root(), &name))
                    };
                    let mut steps = 0usize;
                    let (id, cart, session) = (bx.id.clone(), bx.cart.clone(), bx.session.clone());
                    let or_label = format!("fix: {}", goal.rsplit("Skills: ").next().unwrap_or("").chars().take(160).collect::<String>());
                    self.or_label(&or_label);
                    let end = self.p2_batch(sandbox, kernel, &id, &cart, &session, &goal, BATCH_STEPS * 2, &mut steps).await;
                    self.or_log(slug, &or_label).await;
                    bx.fresh = false;
                    match end {
                        BatchEnd::NoModel => return Err(Error::Other("P2 isn't connected. Connect Claude to re-test skills".into())),
                        BatchEnd::OutOfCredits => {
                            // Not this skill's fault: it isn't run, it keeps its status.
                            pool.p2_stopped.store(true, Ordering::SeqCst);
                            pool.limit_skipped.lock().unwrap().push(name.clone());
                            self.log(format!("{slug}{tag}: {name} not re-tested: P2 hit the Claude usage limit; it keeps its old status")).await;
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                let st = self.verify_warm_one(sandbox, manager, bx, &name).await;
                if st != "skipped" {
                    copy_back(bx, &name)?;
                    pool.done.fetch_add(1, Ordering::SeqCst);
                }
                pool.count(&st);
                self.log(format!("{slug}{tag}: {name} re-tested: {st}")).await;
                self.status.lock().await.veins_done += 1;
            }
            Item::Verify(name) => {
                let st = self.verify_warm_one(sandbox, manager, bx, &name).await;
                if st != "skipped" {
                    copy_back(bx, &name)?;
                    pool.done.fetch_add(1, Ordering::SeqCst);
                }
                pool.count(&st);
                if pool.workers > 1 {
                    self.log(format!("{slug}{tag}: {name}: {st}")).await;
                }
                self.status.lock().await.veins_done += 1;
            }
            Item::ProveP2(batch, i, of) => {
                let goal = format!("{PROVE_RULES}\n\nProve batch {i} of {of}. Skills: {}", batch.join(", "));
                let (id, cart, session) = (bx.id.clone(), bx.cart.clone(), bx.session.clone());
                let mut steps = 0usize;
                let or_label = format!("fix: {}", goal.rsplit("Skills: ").next().unwrap_or("").chars().take(160).collect::<String>());
                self.or_label(&or_label);
                let end = self.p2_batch(sandbox, kernel, &id, &cart, &session, &goal, PROVE_STEPS, &mut steps).await;
                self.or_log(slug, &or_label).await;
                pool.steps.fetch_add(steps, Ordering::SeqCst);
                // P2 worked in the box: check it before trusting it with a verify.
                bx.fresh = false;
                match end {
                    BatchEnd::OutOfCredits => {
                        pool.p2_stopped.store(true, Ordering::SeqCst);
                        pool.limit_skipped.lock().unwrap().extend(batch.iter().cloned());
                        return Ok(());
                    }
                    BatchEnd::NoModel => {
                        pool.p2_stopped.store(true, Ordering::SeqCst);
                        return Ok(());
                    }
                    _ => {}
                }
                let mut c: std::collections::BTreeMap<String, usize> = Default::default();
                for n in &batch {
                    let st = self.verify_warm_one(sandbox, manager, bx, n).await;
                    if st != "skipped" {
                        copy_back(bx, n)?;
                    }
                    pool.count(&st);
                    *c.entry(st).or_default() += 1;
                }
                self.log(format!("{slug}{tag}: prove batch {i} checked by SkillBridge: {}", tally(&c))).await;
                self.status.lock().await.veins_done += batch.len();
            }
        }
        Ok(())
    }
}

/// The box a prove or retest batch runs every skill's verify in.
struct WarmBox {
    id: String,
    cart: PathBuf,
    session: super::Session,
    /// The box's /out/skills on the host (or the hold folder while the box
    /// is being swapped).
    out_skills: PathBuf,
    /// The job's lease. Set: the box may be swapped for a fresh one when a
    /// verify breaks it. None (mining): never swapped.
    lease: Option<BoxLease>,
    recycled: usize,
    /// Nothing has run in it since it started (no health check needed).
    fresh: bool,
    /// The last verify left the box in doubt: swap it before the next one.
    suspect: bool,
    /// No box left (a fresh one failed): the rest of the batch is skipped.
    dead: bool,
    /// One of several boxes of a parallel batch: reads the save cache
    /// through shared mounts (so does its replacement).
    shared: bool,
    /// " [box 2]" in a parallel batch's log lines, else empty.
    tag: String,
    /// The batch's turns for CPU-heavy verifies (None: mining, one box).
    gate: Option<Arc<tokio::sync::Semaphore>>,
}

impl WarmBox {
    /// End of the batch: eject the box once and drop any hold folder. (A
    /// batch that stopped early may still have a box; one whose fresh box
    /// failed has none, and the eject is then a no-op.)
    async fn finish(&mut self, sandbox: &SandboxManager, manager: &WorkspaceManager, save: bool, reason: &str) {
        let _ = sandbox.eject(&self.id, save, reason).await;
        let hold = hold_dir(manager.root(), &self.id);
        if self.out_skills.starts_with(manager.root().join(".sandboxes")) && self.out_skills.file_name().is_some_and(|n| n.to_string_lossy().starts_with("hold-")) {
            let _ = std::fs::remove_dir_all(&self.out_skills);
        }
        let _ = std::fs::remove_dir_all(hold);
    }
}

/// Where a batch sets its skills aside while it swaps boxes. Under the
/// sandboxes folder, which is wiped when SkillBridge starts.
fn hold_dir(root: &Path, id: &str) -> PathBuf {
    root.join(".sandboxes").join(format!("hold-{id}"))
}

/// Add a skill to its cartridge's group, keeping the order they came in.
fn group_by_cartridge(groups: &mut Vec<(String, Vec<String>)>, slug: String, name: String) {
    match groups.iter_mut().find(|(s, _)| *s == slug) {
        Some((_, v)) => {
            if !v.contains(&name) {
                v.push(name);
            }
        }
        None => groups.push((slug, vec![name])),
    }
}

/// "3 proven, 1 failed".
fn tally(c: &std::collections::BTreeMap<String, usize>) -> String {
    if c.is_empty() {
        return "no new skills".into();
    }
    c.iter()
        .map(|(k, v)| format!("{v} {}", match k.as_str() { "pass" => "proven", "fail" => "failed", "needs" => "need gear", "reference" => "reference", "untested" => "unproven", "skipped" => "skipped (no box left)", o => o }))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What SkillBridge runs for one skill's verify.sh: from /cartridge, under the
/// same `timeout 100` as always, exit code and output its own.
///
/// In an isolated box, which a batch reuses for skill after skill, the run is
/// fenced so the next skill starts clean. Before: note the processes, /tmp,
/// $OUT_DIR and /cartridge; give the verify a fresh empty TMPDIR. After:
/// kill every process it left running, then delete what it added at the top
/// of /tmp, $OUT_DIR (skills/ stays) and /cartridge (.dos stays: gear). Every
/// verify is also its own `sh -c`, so env and cwd never carry over. The fence
/// uses only shell builtins (no grep/ps in slim images), and its own output
/// is discarded. On the local runtime (no isolation; the "box" is the host)
/// nothing is swept or killed.
/// The fail note for a verify script that proves nothing (prove and the
/// verify_check tool give the same words).
pub const TRIVIAL_VERIFY_NOTE: &str = "its verify script proves nothing (only echo, file reads, environment probes like `uname` or `|| true`)";

/// Veins of `batch` that a skill written since `before` names in its
/// `skillbridge-vein` (the per-vein done rule for a partial tools batch).
pub fn veins_done_by_skills(out_skills: &Path, before: &[String], batch: &[&Vein]) -> Vec<String> {
    let mut named: Vec<String> = vec![];
    for n in skill_dirs(out_skills).into_iter().filter(|n| !before.contains(n)) {
        let Ok(md) = std::fs::read_to_string(out_skills.join(&n).join("SKILL.md")) else { continue };
        let f = parse_front(&md);
        if let Some(v) = meta(&f, "skillbridge-vein") {
            named.push(v.trim().trim_matches(|c| c == '"' || c == '\'').trim().to_string());
        }
    }
    batch.iter().filter(|v| named.iter().any(|n| n == &v.path)).map(|v| v.path.clone()).collect()
}

/// What the verify_check tool found. Advisory: nothing is written.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifyCheck {
    /// pass | fail | needs | reference | untested | shipped | quarantined
    pub status: String,
    pub code: Option<i32>,
    /// The exact note prove would give on a fail.
    pub reason: String,
    pub tail: String,
}

impl VerifyCheck {
    pub fn text(&self) -> String {
        let mut t = format!("verify_check: {}", self.status);
        if let Some(c) = self.code {
            t.push_str(&format!(" (exit {c})"));
        }
        if !self.reason.is_empty() {
            t.push_str(&format!("\nreason: {}", self.reason));
        }
        if !self.tail.is_empty() {
            t.push_str(&format!("\nlast lines:\n{}", self.tail));
        }
        t.push_str("\n(advisory: SkillBridge's own verify run after the batch sets the status)");
        t
    }
}

/// SkillBridge's prove checks for one skill, run in box `id`, with no
/// writes at all: the same pre-checks (`run_check`, `trivial_script`), the
/// same `verify_command`, the same fail notes as `verify_one_inner`, but no
/// SKILL.md, verify.log or status change.
pub async fn verify_check_for(sandbox: &SandboxManager, id: &str, dir: &Path) -> VerifyCheck {
    let none = |st: &str, reason: String| VerifyCheck { status: st.into(), code: None, reason, tail: String::new() };
    let Ok(md) = std::fs::read_to_string(dir.join("SKILL.md")) else { return none("fail", "no SKILL.md".into()) };
    let f = parse_front(&md);
    if meta(&f, "skillbridge-verified") == Some("shipped") {
        return none("shipped", String::new());
    }
    let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let Ok(src) = std::fs::read_to_string(dir.join("scripts").join("verify.sh")) else {
        return match meta(&f, "skillbridge-needs").map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) if n.to_lowercase().starts_with("reference") => none("reference", String::new()),
            Some(_) => none("needs", String::new()),
            None => none("untested", "no scripts/verify.sh and no skillbridge-needs".into()),
        };
    };
    if let Err(why) = run_check(dir) {
        return none("fail", why);
    }
    if trivial_script(&src) {
        return none("fail", TRIVIAL_VERIFY_NOTE.into());
    }
    let flagged = super::safety::precheck(dir);
    if !flagged.is_empty() {
        return none("quarantined", clip_line(&flagged.join(" | "), 600));
    }
    let isolated = sandbox.get(id).await.map(|s| s.isolated).unwrap_or(false);
    // The advisory check keeps the engine default limit: the model's tool
    // call around it is sized for that (MCP tool timeout 150 s). When the
    // cartridge's own verify gets longer, a timeout here says so.
    let cmd = verify_command(&name, isolated, VERIFY_SECS);
    let (cart_secs, _) = box_verify_limits(sandbox, id).await;
    let tty = super::pty::skill_tty(meta(&f, super::pty::TTY_KEY), dir);
    let res = match &tty {
        Some(t) => sandbox.exec_tty(id, &cmd, &t.keys, super::EXEC_TIMEOUT_SECS).await,
        None => sandbox.exec(id, &cmd).await,
    };
    let res = match res {
        Ok(r) if tty.is_none() && r.code != Some(0) && !r.timed_out && super::pty::no_tty_error(&r.output) => sandbox.exec_tty(id, &cmd, &[], super::EXEC_TIMEOUT_SECS).await,
        other => other,
    };
    match res {
        Ok(r) => {
            let last: String = r.output.lines().rev().take(20).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
            if r.code == Some(0) && !r.timed_out {
                VerifyCheck { status: "pass".into(), code: r.code, reason: String::new(), tail: last }
            } else {
                let tail: Vec<&str> = r.output.lines().rev().filter(|l| !l.trim().is_empty()).take(2).collect();
                let code = if r.timed_out { "timed out".to_string() } else { format!("exit {}", r.code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())) };
                let reason = clip_line(&format!("verify.sh {code}: {}", tail.into_iter().rev().collect::<Vec<_>>().join(" / ")), 220);
                let reason = match advisory_timeout_note(r.code, r.timed_out, cart_secs) {
                    Some(n) => format!("{reason} ({n})"),
                    None => reason,
                };
                VerifyCheck { status: "fail".into(), code: r.code, reason, tail: last }
            }
        }
        Err(e) => none("fail", clip_line(&e.to_string(), 220)),
    }
}

/// The cartridge's coverage report (`reports/<slug>.coverage.{json,md}` of
/// `lib_dir()`, the shadow inside a shadow job) recomputed from its skills'
/// current statuses. Only a cartridge with a saved surface has a report; an
/// unchanged report is not rewritten (`coverage::write_report`).
pub fn refresh_coverage_report(root: &Path, slug: &str) -> Option<super::coverage::Coverage> {
    let c = super::coverage::compute(root, slug);
    if !c.scanned {
        return None;
    }
    super::coverage::write_report(root, &c);
    Some(c)
}

/// A note for an advisory check (default limit) that ran out of time when
/// the cartridge's own verify gets longer (`cart_secs`).
pub fn advisory_timeout_note(code: Option<i32>, timed_out: bool, cart_secs: u64) -> Option<String> {
    ((timed_out || code == Some(124)) && cart_secs > VERIFY_SECS).then(|| format!("this check stops at {VERIFY_SECS} s; SkillBridge's own verify gives this cartridge {cart_secs} s, so a verify that only ran out of time here can still pass there"))
}

/// The verify run of skill `name`, its verify.sh limited to `secs`
/// (`verify_secs_with`; `VERIFY_SECS` by default).
pub fn verify_command(name: &str, isolated: bool, secs: u64) -> String {
    let run = format!("timeout {secs} bash \"${{OUT_DIR:-/out}}/skills/{name}/scripts/verify.sh\" 2>&1");
    if !isolated {
        return format!("cd /cartridge 2>/dev/null; {run}");
    }
    VERIFY_FENCE.replace("{RECORD}", super::safety::RECORDER).replace("{RUN}", &run).replace("{NAME}", name)
}

/// `verify_command` with the cartridge's programs (`bins`) replaced by
/// `stub` on PATH for the verify run only (the discrimination check).
pub fn verify_command_stubbed(name: &str, isolated: bool, bins: &[String], stub: super::discrim::Stub, secs: u64) -> String {
    let plain = format!("timeout {secs} bash \"${{OUT_DIR:-/out}}/skills/{name}/scripts/verify.sh\" 2>&1");
    let run = super::discrim::stub_run(&plain, bins, stub);
    if !isolated {
        return format!("cd /cartridge 2>/dev/null; {run}");
    }
    VERIFY_FENCE.replace("{RECORD}", super::safety::RECORDER).replace("{RUN}", &run).replace("{NAME}", name)
}

/// What a skill's last passing verify proved: `<files hash>@<cartridge pin>`
/// (the hash folds in `discrim::DISCRIM_VERSION`).
pub const PROOF_FILE: &str = "verify.proof";
/// Beside verify.proof: the sha256 of the skill's intents.md when that proof
/// was written (empty: it had none). Informational only: it is not part of
/// `skill_proof_hash` (assets/ never is), and a change never re-verifies or
/// invalidates anything; search, the Gateway and packages only show it as
/// `asks_stale`.
pub const PROOF_INTENTS_FILE: &str = "verify.intents-sha";

/// The sha256 of a skill's intents.md ("" when it has none).
pub fn intents_sha(dir: &Path) -> String {
    std::fs::read(dir.join(super::skillindex::INTENTS_FILE)).map(|b| super::probe::sha256_hex(&b)).unwrap_or_default()
}

/// Record the intents.md sha next to a proof just written.
pub fn record_proof_intents(dir: &Path) {
    let _ = std::fs::write(dir.join("assets").join(PROOF_INTENTS_FILE), intents_sha(dir));
}

/// Whether the asks changed since the skill's proof: None when no proof
/// recorded an intents sha (older proofs, unproven skills), else whether the
/// current intents.md differs from the recorded one.
pub fn asks_stale(dir: &Path) -> Option<bool> {
    if !dir.join("assets").join(PROOF_FILE).is_file() {
        return None;
    }
    let rec = std::fs::read_to_string(dir.join("assets").join(PROOF_INTENTS_FILE)).ok()?;
    Some(rec.trim() != intents_sha(dir))
}

/// A hash of the files that decide a skill's proof: SKILL.md (without the
/// status lines a verify itself writes) and every file under scripts/.
pub fn skill_proof_hash(dir: &Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // A proof recorded before (or by an older) discrimination check doesn't
    // count: the skill is verified, and checked, once more.
    super::discrim::DISCRIM_VERSION.hash(&mut h);
    let md = std::fs::read_to_string(dir.join("SKILL.md")).unwrap_or_default();
    for l in md.lines() {
        // Written by the verify run itself (status, proof, run, failure,
        // timing, quarantine, runtime record) or by the index (category,
        // tags): never part of what a proof proved, so writing them never
        // forces a re-prove.
        let l = super::legacy::canonical_line(l);
        let t = l.trim_start();
        if ["domain-os-verified:", "domain-os-run:", "domain-os-proof:", "domain-os-fail:", "domain-os-fail-at:", "domain-os-last-fail:", "domain-os-last-fail-at:", "domain-os-quarantine:", "domain-os-touched:", "domain-os-category:", "domain-os-tags:", "domain-os-discrim:"].iter().any(|k| t.starts_with(k)) {
            continue;
        }
        l.as_ref().hash(&mut h);
    }
    fn walk(d: &Path, rel: &str, h: &mut std::collections::hash_map::DefaultHasher) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        let mut es: Vec<_> = rd.flatten().collect();
        es.sort_by_key(|e| e.file_name());
        for e in es {
            let r = format!("{rel}/{}", e.file_name().to_string_lossy());
            if e.path().is_dir() {
                walk(&e.path(), &r, h);
            } else {
                r.hash(h);
                std::fs::read(e.path()).ok().hash(h);
            }
        }
    }
    walk(&dir.join("scripts"), "scripts", &mut h);
    format!("{:016x}", h.finish())
}

pub fn proof_key(dir: &Path, pin: &str) -> String {
    format!("{}@{pin}", skill_proof_hash(dir))
}

fn read_proof(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("assets").join(PROOF_FILE)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Side files of a traced verify (intent loop), in the skill's assets/ and
/// removed right after the run: bash's xtrace of verify.sh, and the
/// BASH_ENV file that gives the trace `<file>:<line>:` (bash ignores PS4
/// from the environment when it runs as root). The BASH_ENV file also
/// stops the trace setup from reaching any script verify.sh runs.
pub const TRACE_FILE: &str = ".dos-verify-trace";
pub const TRACE_ENV_FILE: &str = ".dos-verify-trace.env";
const TRACE_ENV: &str = "PS4='+ ${BASH_SOURCE##*/}:${LINENO}: '\nunset BASH_ENV\nexport -n BASH_XTRACEFD\n";
/// Most trace bytes read back (the end holds the failing step).
const TRACE_MAX: usize = 64 * 1024;

/// `verify_command` with the verify.sh run traced to `assets/.dos-verify-trace`
/// (fd 9; stdout/stderr, and so verify.log, as untraced). Same exit code.
pub fn verify_command_traced(name: &str, isolated: bool, secs: u64) -> String {
    let plain = format!("timeout {secs} bash \"${{OUT_DIR:-/out}}/skills/{name}/scripts/verify.sh\" 2>&1");
    let a = format!("${{OUT_DIR:-/out}}/skills/{name}/assets");
    let traced = format!("{{ exec 9>\"{a}/{TRACE_FILE}\"; }} 2>/dev/null || exec 9>/dev/null; BASH_ENV=\"{a}/{TRACE_ENV_FILE}\" BASH_XTRACEFD=9 timeout {secs} bash -x \"${{OUT_DIR:-/out}}/skills/{name}/scripts/verify.sh\" 2>&1");
    verify_command(name, isolated, secs).replacen(&plain, &traced, 1)
}

const VERIFY_FENCE: &str = r#"__ls(){ r=/; for f in "$1"/* "$1"/.[!.]* "$1"/..?*; do { [ -e "$f" ] || [ -L "$f" ]; } && r="$r${f##*/}/"; done; printf %s "$r"; }
__sweep(){ for f in "$1"/* "$1"/.[!.]* "$1"/..?*; do { [ -e "$f" ] || [ -L "$f" ]; } || continue; n=${f##*/}; case "$2" in *"/$n/"*) continue;; esac; case "/$3/" in *"/$n/"*) continue;; esac; rm -rf -- "$f"; done; }
export TMPDIR=/tmp/dos-verify-{NAME}; rm -rf "$TMPDIR"
__O=${OUT_DIR:-/out}; __P0=" "; for p in /proc/[0-9]*; do __P0="$__P0${p#/proc/} "; done
__T0=$(__ls /tmp); __O0=$(__ls "$__O"); __C0=$(__ls /cartridge)
mkdir -p "$TMPDIR"; __MARK="/tmp/.dos-mark-{NAME}"; : > "$__MARK"; mkdir -p "$__O/skills/{NAME}/assets"
cd /cartridge 2>/dev/null; {RUN}
__rc=$?
{RECORD}
{ if [ "${#__P0}" -gt 3 ]; then for p in /proc/[0-9]*; do p=${p#/proc/}; case "$__P0" in *" $p "*) ;; *) [ "$p" = "$$" ] || [ "$p" = 1 ] || kill -9 "$p";; esac; done; fi
  __sweep /tmp "$__T0" ""; __sweep "$__O" "$__O0" skills; __sweep /cartridge "$__C0" .dos; } >/dev/null 2>&1
exit $__rc"#;

// ------------------------------------------------------------------ fix log

/// One entry of the fix log.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FixInfo {
    pub id: String,
    pub skill: String,
    pub cartridge: String,
    pub kind: String,
    /// When it was fixed, Arizona time (MST, no daylight saving).
    pub when: String,
    pub problem: String,
    /// File name inside `.skill-library/fixes/`.
    pub file: String,
}

/// `ms` since the epoch as `2026-12-11 21:40 MST` (Arizona is UTC-7 all year).
pub fn mst(ms: u64) -> String {
    let secs = (ms / 1000) as i64 - 7 * 3600;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} MST", rem / 3600, (rem % 3600) / 60)
}

/// Keep the failing version of a skill (SKILL.md, verify.sh, its log) so a
/// later fix can show exactly what changed.
fn snapshot_failure(dir: &Path) {
    let to = dir.join("assets").join("failed");
    let _ = std::fs::create_dir_all(&to);
    let _ = std::fs::copy(dir.join("SKILL.md"), to.join("SKILL.md"));
    let _ = std::fs::copy(dir.join("scripts").join("verify.sh"), to.join("verify.sh"));
    let _ = std::fs::copy(dir.join("scripts").join("run.sh"), to.join("run.sh"));
    let _ = std::fs::copy(dir.join("assets").join("verify.log"), to.join("verify.log"));
}

/// Lines only in `a` (-) and only in `b` (+), in order. Plain and readable.
fn line_diff(a: &str, b: &str) -> Vec<String> {
    let (x, y): (Vec<&str>, Vec<&str>) = (a.lines().collect(), b.lines().collect());
    let (n, m) = (x.len().min(2000), y.len().min(2000));
    let mut t = vec![vec![0u16; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            t[i][j] = if x[i] == y[j] { t[i + 1][j + 1] + 1 } else { t[i + 1][j].max(t[i][j + 1]) };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, vec![]);
    while i < n || j < m {
        if i < n && j < m && x[i] == y[j] {
            i += 1;
            j += 1;
        } else if j < m && (i == n || t[i][j + 1] >= t[i + 1][j]) {
            out.push(format!("+ {}", y[j]));
            j += 1;
        } else {
            out.push(format!("- {}", x[i]));
            i += 1;
        }
    }
    out
}

fn tail(s: &str, n: usize) -> String {
    let v: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    v[v.len().saturating_sub(n)..].join("\n")
}

/// Next fix id. Ids only count up: a counter file keeps deleted ids used.
fn next_fix_id(dir: &Path) -> u32 {
    let seen = std::fs::read_dir(dir)
        .map(|r| r.flatten().filter_map(|e| e.file_name().to_string_lossy().strip_prefix('F').and_then(|s| s.split('-').next().and_then(|n| n.parse::<u32>().ok()))).max().unwrap_or(0))
        .unwrap_or(0);
    let counter = std::fs::read_to_string(dir.join(".last")).ok().and_then(|s| s.trim().parse::<u32>().ok()).unwrap_or(0);
    let id = seen.max(counter).max(FIRST_FIX - 1) + 1;
    let _ = std::fs::write(dir.join(".last"), id.to_string());
    id
}

/// Every library skill that passed after failing gets a fix file. Runs
/// whenever the library is read, so no path that fixes a skill misses it.
pub fn record_fixes(root: &Path) -> Vec<String> {
    let lib = root.join(lib_dir()).join(SKILLS);
    let fdir = root.join(lib_dir()).join(FIXES);
    let mut made = vec![];
    let Ok(rd) = std::fs::read_dir(&lib) else { return made };
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    dirs.sort();
    for dir in dirs {
        let p = dir.join("SKILL.md");
        let Ok(md) = std::fs::read_to_string(&p) else { continue };
        let mut f = parse_front(&md);
        let st = status_of(&f);
        let Some(why) = meta(&f, "skillbridge-last-fail").map(String::from) else { continue };
        if st != "pass" && st != "shipped" {
            continue;
        }
        let _ = std::fs::create_dir_all(&fdir);
        let id = format!("F{}", next_fix_id(&fdir));
        let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let slug = meta(&f, "skillbridge-cartridge").unwrap_or("").to_string();
        let kind = kind_of(&f);
        let now = crate::cartridge::now_ms();
        let failed_at = meta(&f, "skillbridge-last-fail-at").and_then(|s| s.parse::<u64>().ok()).map(mst);
        let before = dir.join("assets").join("failed");
        let read = |q: PathBuf| std::fs::read_to_string(q).unwrap_or_default();
        let old_md = parse_front(&read(before.join("SKILL.md"))).body;
        let kept = before.join("SKILL.md").is_file();
        let diff_md = if kept { line_diff(&old_md, &f.body) } else { vec![] };
        let diff_sh = if kept { line_diff(&read(before.join("verify.sh")), &read(dir.join("scripts").join("verify.sh"))) } else { vec![] };
        let diff_run = if kept { line_diff(&read(before.join("run.sh")), &read(dir.join("scripts").join("run.sh"))) } else { vec![] };
        let fail_log = tail(&read(before.join("verify.log")), 15);
        let pass_log = tail(&read(dir.join("assets").join("verify.log")), 8);
        let block = |v: &[String]| -> String {
            if !kept {
                "(the failing version wasn't kept: it failed before the fix log existed)".into()
            } else if v.is_empty() {
                "(no change)".into()
            } else {
                let mut s = v.iter().take(80).cloned().collect::<Vec<_>>().join("\n");
                if v.len() > 80 {
                    s.push_str(&format!("\n... {} more lines", v.len() - 80));
                }
                format!("```diff\n{s}\n```")
            }
        };
        let doc = format!(
            "---\nid: {id}\nskill: {name}\ncartridge: {slug}\nkind: {kind}\nwhen: {when}\n---\n# {id} · {name}\n\n\
             **When:** fixed {when}{first}\n**Cartridge:** {slug} · **Skill:** {name} ({kup})\n\n\
             ## Problem\n{why}\n\n{flog}\
             ## Fix\nWhat changed in SKILL.md:\n{dmd}\n\nWhat changed in scripts/verify.sh:\n{dsh}\n\nWhat changed in scripts/run.sh:\n{drun}\n\n\
             ## Proof\nSkillBridge ran scripts/verify.sh: exit 0.\n{plog}\n\
             ## For P2\nIf {name} fails this way again, start from this fix. The skill: skills/{name}/SKILL.md. The failing version is kept in skills/{name}/assets/before-{id}/.\n",
            when = mst(now),
            first = failed_at.map(|t| format!(" (first failed {t})")).unwrap_or_default(),
            kup = kind.to_uppercase(),
            flog = if fail_log.is_empty() { String::new() } else { format!("Failing run:\n```\n{fail_log}\n```\n\n") },
            dmd = block(&diff_md),
            dsh = block(&diff_sh),
            drun = block(&diff_run),
            plog = if pass_log.is_empty() { String::new() } else { format!("```\n{pass_log}\n```\n") },
        );
        let file = format!("{id}-{name}.md");
        if std::fs::write(fdir.join(&file), doc).is_err() {
            continue;
        }
        if before.is_dir() {
            let _ = std::fs::rename(&before, dir.join("assets").join(format!("before-{id}")));
        }
        let mut ids = list_meta(&f, "skillbridge-fixes");
        ids.push(id.clone());
        set_meta(&mut f, "skillbridge-fixes", &ids.join(", "));
        del_meta(&mut f, "skillbridge-last-fail");
        del_meta(&mut f, "skillbridge-last-fail-at");
        let _ = std::fs::write(&p, render_front(&f));
        made.push(id);
    }
    made
}

/// The fix log, newest first.
pub fn fixes(root: &Path) -> Vec<FixInfo> {
    let dir = root.join(lib_dir()).join(FIXES);
    let mut v = vec![];
    let Ok(rd) = std::fs::read_dir(&dir) else { return v };
    for e in rd.flatten() {
        let file = e.file_name().to_string_lossy().to_string();
        if !file.starts_with('F') || !file.ends_with(".md") {
            continue;
        }
        let Ok(md) = std::fs::read_to_string(e.path()) else { continue };
        let head = |k: &str| md.lines().take(8).find_map(|l| l.strip_prefix(&format!("{k}: ")).map(|x| x.trim().to_string())).unwrap_or_default();
        let problem = md.split("## Problem\n").nth(1).and_then(|r| r.lines().next()).map(|l| clip_line(l, 140)).unwrap_or_default();
        v.push(FixInfo { id: head("id"), skill: head("skill"), cartridge: head("cartridge"), kind: head("kind"), when: head("when"), problem, file });
    }
    v.sort_by_key(|x| std::cmp::Reverse(x.id.trim_start_matches('F').parse::<u32>().unwrap_or(0)));
    v
}

/// One fix file by id (F101) or file name.
pub fn read_fix(root: &Path, id: &str) -> Result<String> {
    let id = safe(id)?;
    let x = fixes(root).into_iter().find(|x| x.id.eq_ignore_ascii_case(id) || x.file == id).ok_or_else(|| Error::Other(format!("no fix {id}")))?;
    Ok(std::fs::read_to_string(root.join(lib_dir()).join(FIXES).join(x.file))?)
}

/// Past fixes of one skill, for P2's goal.
fn fix_notes(root: &Path, name: &str) -> String {
    let mut out = String::new();
    for x in fixes(root).into_iter().filter(|x| x.skill == name).take(3) {
        if let Ok(md) = read_fix(root, &x.id) {
            out.push_str(&format!("\n\nPAST FIX {} for this skill (don't repeat what already failed):\n{}", x.id, md.chars().take(1500).collect::<String>()));
        }
    }
    out
}

pub fn library_root(manager: &WorkspaceManager) -> PathBuf {
    manager.root().join(lib_dir()).join(SKILLS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dos-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn verify_command_keeps_the_100s_limit_and_fences_shared_boxes() {
        // Local runtime (no isolation): exactly the command it always was.
        assert_eq!(verify_command("rea-trace", false, VERIFY_SECS), "cd /cartridge 2>/dev/null; timeout 100 bash \"${OUT_DIR:-/out}/skills/rea-trace/scripts/verify.sh\" 2>&1");
        let c = verify_command("rea-trace", true, VERIFY_SECS);
        assert!(c.contains("cd /cartridge 2>/dev/null; timeout 100 bash \"${OUT_DIR:-/out}/skills/rea-trace/scripts/verify.sh\" 2>&1\n__rc=$?"));
        assert!(c.contains("export TMPDIR=/tmp/dos-verify-rea-trace;"), "fresh scratch dir per skill");
        assert!(c.contains("__sweep \"$__O\" \"$__O0\" skills"), "skills/ is never swept");
        assert!(c.contains("__sweep /cartridge \"$__C0\" .dos"), "the gear in .dos is never swept");
        assert!(c.contains("[ \"$p\" = 1 ]"), "never kills the box's own pid 1");
        assert!(c.trim_end().ends_with("exit $__rc"), "the verify's own exit code");
        assert!(!c.contains("{RUN}") && !c.contains("{NAME}"));
    }

    #[test]
    fn verify_limit_comes_from_the_run_config_with_the_old_default() {
        use super::super::runconfig::{self, RunConfig};
        let d = RunConfig::default();
        assert_eq!(verify_secs_with(&d), VERIFY_SECS);
        assert_eq!(verify_exec_secs(verify_secs_with(&d)), super::super::EXEC_TIMEOUT_SECS, "default: the same 120 s box exec as always");
        let c: RunConfig = toml::from_str("verify_timeout_secs = 1800\n").unwrap();
        assert_eq!(verify_secs_with(&c), 1800);
        assert_eq!(verify_exec_secs(1800), 1820, "the box exec outlives the in-box timeout");
        assert_eq!(verify_secs_with(&RunConfig { verify_timeout_secs: Some(0), ..Default::default() }), MIN_VERIFY_SECS);
        assert_eq!(verify_secs_with(&RunConfig { verify_timeout_secs: Some(10_000_000), ..Default::default() }), MAX_VERIFY_SECS);
        assert!(!toml::to_string(&d).unwrap().contains("verify_timeout_secs"), "unset: no new key in a saved config");
        let root = tmp("vlimit");
        std::fs::create_dir_all(runconfig::path(&root, "big").parent().unwrap()).unwrap();
        std::fs::write(runconfig::path(&root, "big"), "heavy_words = [\"x\"]\nverify_timeout_secs = 1800\n").unwrap();
        assert_eq!(verify_secs_with(&runconfig::load(&root, "big").unwrap()), 1800);
        assert_eq!(verify_secs_with(&runconfig::load(&root, "other").unwrap()), VERIFY_SECS, "a cartridge without the key keeps 100 s");
        std::fs::write(runconfig::path(&root, "big"), "verify_timeout_secs = \"long\"\n").unwrap();
        assert!(runconfig::load(&root, "big").is_err(), "a bad value is loud, never a silent default");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_commands_carry_the_cartridge_limit_everywhere() {
        use super::super::discrim::Stub;
        for iso in [false, true] {
            let d = verify_command("s", iso, VERIFY_SECS);
            let l = verify_command("s", iso, 1800);
            assert_eq!(l, d.replace("timeout 100 bash", "timeout 1800 bash"));
            assert!(!l.contains("timeout 100 "), "{l}");
            let t = verify_command_traced("s", iso, 1800);
            assert!(t.contains("BASH_XTRACEFD=9 timeout 1800 bash -x"), "{t}");
            assert_eq!(t, verify_command_traced("s", iso, VERIFY_SECS).replace("timeout 100 bash", "timeout 1800 bash"));
            for stub in [Stub::Silent, Stub::Junk] {
                let sd = verify_command_stubbed("s", iso, &["prog".to_string()], stub, VERIFY_SECS);
                let sl = verify_command_stubbed("s", iso, &["prog".to_string()], stub, 1800);
                assert!(sd.contains("timeout 100 bash"), "{sd}");
                assert_eq!(sl, sd.replace("timeout 100 bash", "timeout 1800 bash"));
            }
            // On a pty the in-box timeout still runs in the foreground.
            assert!(super::super::pty::foreground_timeouts(&l).contains("timeout --foreground 1800 bash"));
        }
    }

    #[test]
    fn advisory_check_says_when_the_cartridge_verify_gets_longer() {
        assert_eq!(advisory_timeout_note(Some(124), false, VERIFY_SECS), None, "default cartridges: the advisory reason is unchanged");
        assert_eq!(advisory_timeout_note(Some(1), false, 1800), None, "a real failure gets no note");
        assert!(advisory_timeout_note(Some(124), false, 1800).unwrap().contains("1800 s"));
        assert!(advisory_timeout_note(None, true, 1800).is_some());
    }

    #[test]
    fn a_batch_refreshes_the_coverage_report_of_its_own_library() {
        use super::super::coverage;
        let root = tmp("covrefresh");
        let shadow = ".skill-library-covtest";
        let rep = root.join(shadow).join("reports");
        with_lib(shadow, || {
            assert!(refresh_coverage_report(&root, "rea").is_none(), "no saved surface: no report");
            assert!(!rep.join("rea.coverage.md").exists());
            let s = coverage::Surface {
                slug: "rea".into(),
                scanned_ms: 1,
                help: "@@BIN rea\nUsage: rea <command>\n\nCommands:\n  scan    Scan a file\n  doctor  Check the install\n".into(),
                command_help: vec![("rea scan".into(), "Usage: rea scan [options] <file>\n\nOptions:\n  --json  json output\n  --deep  deep scan\n".into()), ("rea doctor".into(), "Usage: rea doctor\n".into())],
                ..Default::default()
            };
            coverage::save_surface(&root, &s).unwrap();
            let d = lib_skill(&root, "rea-scan-json", "  skillbridge-kind: \"wet\"\n  skillbridge-vein: \"wet:rea scan\"\n  skillbridge-verified: \"needs\"\n");
            let md = |st: &str| { let proof = if st == "pass" { "  skillbridge-proof: \"scripts/verify.sh exit 0\"\n" } else { "" }; format!("---\nname: rea-scan-json\ndescription: d\nmetadata:\n  skillbridge-cartridge: rea\n  skillbridge-kind: \"wet\"\n  skillbridge-vein: \"wet:rea scan\"\n  skillbridge-verified: \"{st}\"\n{proof}---\n# Steps\n1. `rea scan --json --deep file.bin`\n2. `rea doctor`\n") };
            std::fs::write(d.join("SKILL.md"), md("needs")).unwrap();
            // Its dry skill (proven needs both a proven wet and a proven dry).
            let dd = lib_skill(&root, "scan-a-file-as-json", "  skillbridge-kind: \"dry\"\n  skillbridge-wet: \"rea-scan-json\"\n  skillbridge-verified: \"pass\"\n");
            std::fs::write(dd.join("SKILL.md"), "---\nname: scan-a-file-as-json\ndescription: d\nmetadata:\n  skillbridge-cartridge: rea\n  skillbridge-kind: \"dry\"\n  skillbridge-wet: \"rea-scan-json\"\n  skillbridge-verified: \"pass\"\n  skillbridge-proof: \"scripts/verify.sh exit 0\"\n---\n# Steps\n1. `rea scan --json --deep file.bin`\n2. `rea doctor`\n").unwrap();
            let c1 = refresh_coverage_report(&root, "rea").expect("a scanned cartridge has a report");
            let m1 = std::fs::read_to_string(rep.join("rea.coverage.md")).unwrap();
            assert_eq!(m1, coverage::markdown(&coverage::compute(&root, "rea")));
            assert!(c1.total > 0);
            // A re-test passes the skill: the report follows.
            std::fs::write(d.join("SKILL.md"), md("pass")).unwrap();
            let c2 = refresh_coverage_report(&root, "rea").unwrap();
            let m2 = std::fs::read_to_string(rep.join("rea.coverage.md")).unwrap();
            assert!(c2.proven_score > c1.proven_score, "{} -> {}", c1.proven_score, c2.proven_score);
            assert_ne!(m1, m2);
            assert_eq!(m2, coverage::markdown(&coverage::compute(&root, "rea")));
        });
        assert!(!root.join(LIBRARY_DIR).join("reports").exists(), "a shadow batch never writes the real library's report");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Runs the fence for real, with its box paths pointed at a temp folder
    /// and `kill` swapped for a log (so nothing outside the test is touched).
    #[cfg(unix)]
    #[test]
    fn verify_fence_cleans_up_and_keeps_the_verify_result() {
        let t = tmp("fence");
        let (tmpd, out, cart) = (t.join("tmp"), t.join("out"), t.join("cartridge"));
        for d in [&tmpd, &out.join("skills/demo/scripts"), &cart.join(".dos/gear")] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(tmpd.join("before.txt"), "kept").unwrap();
        std::fs::write(out.join("REPORT.md"), "kept").unwrap();
        std::fs::write(cart.join("main.py"), "kept").unwrap();
        let bg = t.join("bgpid");
        let script = format!(
            "echo verify says hi\npwd > {t}/cwd\n[ -d \"$TMPDIR\" ] && [ -z \"$(ls -A \"$TMPDIR\")\" ] && echo fresh-tmpdir\ntouch \"$TMPDIR/scratch\"\necho junk > {tmp}/left-in-tmp\nmkdir {out}/junk\ntouch {cart}/build.o\nmkdir -p {cart}/.dos/gear/new\nsleep 300 >/dev/null 2>&1 &\necho $! > {bg}\nexit 3\n",
            t = t.display(),
            tmp = tmpd.display(),
            out = out.display(),
            cart = cart.display(),
            bg = bg.display()
        );
        std::fs::write(out.join("skills/demo/scripts/verify.sh"), script).unwrap();
        let killed = t.join("killed");
        let cmd = verify_command("demo", true, VERIFY_SECS)
            .replace("/tmp", &tmpd.display().to_string())
            .replace("/cartridge", &cart.display().to_string())
            .replace("kill -9 \"$p\"", &format!("echo \"$p\" >> {}", killed.display()));
        let o = std::process::Command::new("sh").arg("-c").arg(&cmd).env("OUT_DIR", &out).output().unwrap();
        let pid = std::fs::read_to_string(&bg).unwrap_or_default().trim().to_string();
        if !pid.is_empty() {
            let _ = std::process::Command::new("kill").args(["-9", &pid]).status();
        }
        let stdout = String::from_utf8_lossy(&o.stdout);
        assert_eq!(o.status.code(), Some(3), "the verify's exit code comes through");
        assert_eq!(stdout.trim(), "verify says hi\nfresh-tmpdir", "only the verify's own output");
        assert_eq!(std::fs::read_to_string(t.join("cwd")).unwrap().trim(), cart.display().to_string(), "runs from /cartridge");
        // Undone: what it added to /tmp (scratch dir too), $OUT_DIR and /cartridge.
        assert!(!tmpd.join("left-in-tmp").exists());
        assert!(!tmpd.join("dos-verify-demo").exists());
        assert!(!out.join("junk").exists());
        assert!(!cart.join("build.o").exists());
        // Kept: what was there before, the skills, and the gear.
        assert!(tmpd.join("before.txt").exists());
        assert!(out.join("REPORT.md").exists());
        assert!(out.join("skills/demo/scripts/verify.sh").exists());
        assert!(cart.join("main.py").exists());
        assert!(cart.join(".dos/gear/new").exists());
        // The runtime record (files written outside the paths) is a side file, never in the verify output.
        assert!(out.join("skills/demo/assets").join(crate::sandbox::safety::RECORD_FILE).exists(), "the fence records what the verify wrote");
        // The background process it left running was picked out to be killed.
        let k = std::fs::read_to_string(&killed).unwrap_or_default();
        assert!(!pid.is_empty() && k.lines().any(|l| l.trim() == pid), "bg pid {pid} in kill list {k:?}");
        let _ = std::fs::remove_dir_all(&t);
    }

    fn host(cpus: f32, mem_mb: u64) -> ParallelInfo {
        ParallelInfo { isolated: true, box_cpus: 2.0, box_memory_mb: 6144, cache: CacheState::Ready, live_box_cpus: 0.0, host_cpus: cpus, mem_available_mb: mem_mb, load1: 0.3 }
    }

    #[test]
    fn worker_count_fits_the_host() {
        // A typical small server: 4 cores, load ~0.3 when idle, ~4.4 GB available
        // (a 9.6 GB model server shares it), REA boxes 2 CPU / 6 GB cap,
        // ~1.5 GB real. CPU (4-1-0.3)*2/2 -> 2; memory (4400-1024)/1536 -> 2.
        let srv = host(4.0, 4_400);
        let p = pick_workers(181, &srv, DEFAULT_MAX_BOXES, None);
        assert_eq!(p.workers, 2, "{}", p.why);
        assert!(p.why.contains("CPU room for 2") && p.why.contains("memory for 2"), "{}", p.why);
        // Busy host (a build running, load 5): one box.
        assert_eq!(pick_workers(181, &ParallelInfo { load1: 5.0, ..srv.clone() }, 3, None).workers, 1);
        // Little memory left: one box.
        assert_eq!(pick_workers(181, &host(4.0, 2_400), 3, None).workers, 1);
        // Perfectly idle with lots of memory: CPU room for 3, the cap.
        assert_eq!(pick_workers(181, &ParallelInfo { load1: 0.0, ..host(4.0, 30_000) }, DEFAULT_MAX_BOXES, None).workers, 3);
        assert_eq!(pick_workers(181, &host(16.0, 64_000), DEFAULT_MAX_BOXES, None).workers, 3, "the cap");
        assert_eq!(pick_workers(181, &host(16.0, 64_000), 6, None).workers, 6);
        // A box's cap below the estimate is what counts.
        assert_eq!(pick_workers(181, &ParallelInfo { box_memory_mb: 512, ..host(16.0, 3_100) }, 6, None).workers, 4);
        // Boxes already running take their CPU out of the room.
        assert_eq!(pick_workers(181, &ParallelInfo { live_box_cpus: 4.0, load1: 4.0, ..host(4.0, 30_000) }, 3, None).workers, 1);
        // Tight host: never fewer than one box.
        assert_eq!(pick_workers(181, &host(1.0, 1_000), 3, None).workers, 1);
        // Never more boxes than skills.
        assert_eq!(pick_workers(2, &host(16.0, 64_000), 6, None).workers, 2);
        assert_eq!(pick_workers(1, &host(16.0, 64_000), 6, Some(4)).workers, 1);
        // The call's override wins over the host check, within the hard max.
        assert_eq!(pick_workers(181, &srv, 3, Some(3)).workers, 3);
        assert_eq!(pick_workers(181, &srv, 3, Some(50)).workers, HARD_MAX_BOXES);
        assert_eq!(pick_workers(181, &srv, 3, Some(0)).workers, 1);
        // No shared cache: extra boxes would each install from scratch.
        let miss = ParallelInfo { cache: CacheState::Missing, ..srv.clone() };
        assert_eq!(pick_workers(181, &miss, 3, None).workers, 1);
        assert_eq!(pick_workers(181, &miss, 3, Some(3)).workers, 1);
        // Local runtime (the host is the box): one, unless asked.
        let local = ParallelInfo { isolated: false, ..srv.clone() };
        assert_eq!(pick_workers(181, &local, 3, None).workers, 1);
        assert_eq!(pick_workers(181, &local, 3, Some(3)).workers, 3);
    }

    #[test]
    fn heavy_verifies_at_once_fit_the_cores() {
        assert_eq!(heavy_limit(&host(4.0, 14_300)), 2, "4 cores / 2-CPU boxes");
        assert_eq!(heavy_limit(&host(2.0, 14_300)), 1);
        assert_eq!(heavy_limit(&ParallelInfo { box_cpus: 1.0, ..host(16.0, 14_300) }), HARD_MAX_BOXES);
    }

    #[test]
    fn rate_limits_are_waited_out_usage_limits_stop() {
        assert!(rate_limited("Claude Code: API Error: 429 Too Many Requests"));
        assert!(rate_limited("anthropic: rate_limit_error: Number of request tokens has exceeded your per-minute rate limit"));
        assert!(rate_limited("Claude Code: API Error: 529 overloaded_error"));
        assert!(!rate_limited("Claude AI usage limit reached|1797100000"));
        assert!(!rate_limited("Your credit balance is too low"));
        assert!(!rate_limited("Claude Code took longer than 5 minutes on one step."));
        assert!(out_of_credits("Claude AI usage limit reached|1797100000"));
        assert!(out_of_credits("429 Too Many Requests"), "a rate limit that outlasts the waits still stops the batch");
    }

    #[test]
    fn heavy_skills_come_from_the_run_config_words_then_the_skills_own_runs() {
        let d = tmp("heavy");
        let words = vec!["analyzeheadless".to_string()];
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(d.join("SKILL.md"), "---\nname: x\n---\n# Find strings\n").unwrap();
        std::fs::write(d.join("scripts/verify.sh"), "node dist/cli.js strings a.bin\n").unwrap();
        assert!(!heavy_skill_with(&d, &words));
        std::fs::write(d.join("scripts/run.sh"), "$TOOL_DIR/support/analyzeHeadless /tmp p -import a.bin\n").unwrap();
        assert!(heavy_skill_with(&d, &words), "never timed: the run config's words decide");
        assert!(!heavy_skill_with(&d, &[]), "no run config: no word list in the engine");
        // Once timed, its own last run decides.
        std::fs::create_dir_all(d.join("assets")).unwrap();
        std::fs::write(d.join("assets").join(VERIFY_MS_FILE), "4200").unwrap();
        assert!(!heavy_skill_with(&d, &words), "a 4 s verify is light whatever it mentions");
        std::fs::write(d.join("assets").join(VERIFY_MS_FILE), "47000").unwrap();
        assert!(heavy_skill_with(&d, &[]));
        let _ = std::fs::remove_dir_all(&d);
    }


    #[tokio::test]
    async fn join_all_runs_every_worker_to_the_end_together() {
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let t = std::time::Instant::now();
        let futs: Vec<_> = (0..3)
            .map(|_| {
                let h = hits.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    h.fetch_add(1, Ordering::SeqCst);
                }
            })
            .collect();
        join_all(futs).await;
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert!(t.elapsed() < Duration::from_millis(500), "they ran at the same time");
    }

    #[test]
    fn the_queue_holds_back_p2_work_once_p2_is_stopped() {
        let pool = Pool {
            slug: "rea".into(),
            kind: BatchKind::Prove,
            p2: true,
            shared: true,
            workers: 2,
            queue: std::sync::Mutex::new(vec![Item::Verify("a".into()), Item::ProveP2(vec!["b".into(), "c".into()], 1, 1), Item::Verify("d".into())].into()),
            p2_stopped: AtomicBool::new(false),
            halt: AtomicBool::new(false),
            error: std::sync::Mutex::new(None),
            done: AtomicUsize::new(0),
            steps: AtomicUsize::new(0),
            recycled: AtomicUsize::new(0),
            limit_skipped: std::sync::Mutex::new(vec![]),
            tally: std::sync::Mutex::new(Default::default()),
            boxes: std::sync::Mutex::new(vec![]),
            gate: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        assert!(matches!(pool.pop(), Some(Item::Verify(n)) if n == "a"));
        pool.p2_stopped.store(true, Ordering::SeqCst);
        assert!(pool.pop().is_none(), "P2 work waits, it isn't run");
        assert_eq!(pool.left(), vec!["b".to_string(), "c".into(), "d".into()], "unrun skills are reported, not marked");
    }

    #[test]
    fn retest_batches_group_by_cartridge_in_order() {
        let mut g = vec![];
        for (slug, name) in [("rea", "rea-trace"), ("tools", "fmt"), ("rea", "rea-decomp"), ("rea", "rea-trace")] {
            group_by_cartridge(&mut g, slug.into(), name.into());
        }
        assert_eq!(g, vec![("rea".to_string(), vec!["rea-trace".to_string(), "rea-decomp".to_string()]), ("tools".to_string(), vec!["fmt".to_string()])]);
        let mut c = std::collections::BTreeMap::new();
        c.insert("pass".to_string(), 3);
        c.insert("skipped".to_string(), 1);
        assert_eq!(tally(&c), "3 proven, 1 skipped (no box left)");
        assert_eq!(tally(&Default::default()), "no new skills");
    }

    #[test]
    fn front_matter_round_trips_without_doubling_escapes() {
        let mut f = Front { name: "x".into(), description: r#"Says "hi" with a \ backslash. Use when the user asks "hi""#.into(), ..Default::default() };
        f.meta.push(("skillbridge-fail".into(), r#"verify.sh exit 1: {"a":"b\"c"}"#.into()));
        let once = render_front(&f);
        let mut g = parse_front(&once);
        assert_eq!(g.description, f.description);
        assert_eq!(meta(&g, "skillbridge-fail"), meta(&f, "skillbridge-fail"));
        for _ in 0..5 {
            g = parse_front(&render_front(&g));
        }
        assert_eq!(render_front(&g), once, "saving again must not change the file");
    }

    #[test]
    fn repair_collapses_backslashes_doubled_by_old_saves() {
        let root = tmp("escrepair");
        let dir = root.join(lib_dir()).join(SKILLS).join("s");
        std::fs::create_dir_all(&dir).unwrap();
        // What the old code left after several saves.
        let bad = "---\nname: s\ndescription: \"Use when the user asks \\\\\\\\\\\\\\\"what is this\\\\\\\\\\\\\\\".\"\nmetadata:\n  skillbridge-fail: \"verify.sh exit 1: {\\\\\\\\\\\\\\\"x\\\\\\\\\\\\\\\":1}\"\n  skillbridge-kind: \"dry\"\n---\n\nbody\n";
        std::fs::write(dir.join("SKILL.md"), bad).unwrap();
        let lib = library(&root);
        assert_eq!(lib[0].description, r#"Use when the user asks "what is this"."#);
        assert_eq!(lib[0].note, r#"verify.sh exit 1: {"x":1}"#);
        let md = std::fs::read_to_string(dir.join("SKILL.md")).unwrap();
        assert!(!md.contains("\\\\"), "{md}");
        assert!(root.join(lib_dir()).join(ESCAPE_REPAIR_MARK).exists());
    }

    #[test]
    fn dry_reply_files_become_new_skill_folders_only() {
        let out = tmp("dryreply");
        std::fs::create_dir_all(out.join("already-here")).unwrap();
        std::fs::write(out.join("already-here").join("SKILL.md"), "keep").unwrap();
        let reply = "=== FILE: list-my-modules/SKILL.md ===\n---\nname: list-my-modules\ndescription: \"x. Use when the user asks y\"\n---\n# T\n=== END FILE ===\n=== FILE: list-my-modules/scripts/run.sh ===\n#!/usr/bin/env bash\nrea x\n=== END FILE ===\n=== FILE: already-here/SKILL.md ===\nclobber\n=== END FILE ===\n=== FILE: taken-one/SKILL.md ===\nx\n=== END FILE ===\n=== FILE: evil/../../etc/SKILL.md ===\nx\n=== END FILE ===\n=== FILE: no-skill-md/scripts/run.sh ===\nx\n=== END FILE ===\n";
        let made = write_reply_files(&out, reply, &["taken-one".to_string()]);
        assert_eq!(made, vec!["list-my-modules".to_string()]);
        assert!(std::fs::read_to_string(out.join("list-my-modules/scripts/run.sh")).unwrap().contains("rea x"));
        assert_eq!(std::fs::read_to_string(out.join("already-here/SKILL.md")).unwrap(), "keep");
        assert!(!out.join("taken-one").exists() && !out.join("no-skill-md").exists());
    }

    #[test]
    fn dry_prompt_carries_wet_skills_in_full_and_the_help() {
        let root = tmp("dryprompt");
        let w = root.join("wet-a");
        std::fs::create_dir_all(w.join("references")).unwrap();
        std::fs::write(w.join("SKILL.md"), "---\nname: wet-a\ndescription: d\n---\nRun `rea inspect-artifact <p> --json`.\n").unwrap();
        std::fs::write(w.join("references").join("more.md"), "DEEP DETAIL").unwrap();
        let mut m = std::collections::HashMap::new();
        m.insert("wet-a".to_string(), w);
        let g = Grounder::new(m, "@@BIN rea\nUsage: rea <command>".into(), vec!["rea".into()], root.clone());
        let v = Vein { kind: "wet".into(), path: "wet:wet-a".into(), title: String::new() };
        let p = dry_prompt(&g, &[&v], &["x".into()], 1, 2);
        assert!(p.contains("rea inspect-artifact <p> --json") && p.contains("DEEP DETAIL") && p.contains("Usage: rea <command>") && p.contains("Taken skill names (pick new ones): x"));
    }

    #[test]
    fn help_commands_parse() {
        let help = "rea 7.0.0\n\nUsage: rea <command> [options]\n\nAnalysis commands:\n  inspect-artifact   Inspect a file\n  extract-artifact   Pull members out\n\nOther commands:\n  help               Show help\n  doctor             Check the environment\n\nIntegrations:\n  mcp  Register as MCP server\n\nExamples:\n  rea analyze app.apk\n\nOptions:\n  --json  Print JSON\n  -v      Verbose\n";
        let c = parse_help_commands(help);
        let names: Vec<&str> = c.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["inspect-artifact", "extract-artifact", "doctor", "mcp"]);
        assert_eq!(c[0].1, "Inspect a file");
        assert!(parse_help_commands("Usage: x\n  --flag  y\n").is_empty());
    }

    /// The one-step P2 loop (the default wet path, no tools API): a step
    /// reply that is tool-call markup gets one corrective note, a repeat
    /// right after it (or a 4th in one batch) fails the batch loud.
    #[test]
    fn step_markup_gets_one_nudge_then_fails_loud() {
        let dsml = "<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"run\" string=\"true\">cd /cartridge && ls";
        assert_eq!(markup_step(dsml, false, 0), MarkupStep::Nudge("|dsml|"));
        match markup_step(dsml, true, 1) {
            MarkupStep::Fail(w) => assert!(w.contains("again right after a corrective nudge"), "{w}"),
            x => panic!("{x:?}"),
        }
        match markup_step(dsml, false, 3) {
            MarkupStep::Fail(w) => assert!(w.contains("4 times in this batch"), "{w}"),
            x => panic!("{x:?}"),
        }
        let note = MARKUP_STEP_NOTE.replace("{marker}", "|dsml|");
        assert!(note.contains("exactly one JSON object") && note.contains("`|dsml|`"));
        // What the real step parser makes of the smoke's reply: no command,
        // done, the markup kept in `say` (so the loop sees it and nothing runs).
        let st = coop::parse_reply(dsml);
        assert!(st.is_none(), "not a JSON step");
        assert!(!bad_reply(dsml), "the opt-in bad-reply nudge never caught it");
    }

    /// batchend: the five replies that ended the five OpenRouter P2 wet
    /// batches of the 14:01 MST Opus 5.5 run (live 31e3e71e), as the
    /// journal recorded them (`P2:` line = the reply's say; the line is cut
    /// at 240 chars). Each was its batch's last call and carried no command:
    /// .dos/v2/calls.jsonl out_chars (say + run) 215, 296, 271, 218, 251.
    /// Each is a progress line, not a finish.
    pub(crate) const RECORDED_END_LINES: [&str; 5] = [
        "Mining batch 1: help, the migration doc and the playbook are read. Next I'm reading `main.py`'s run flow and `reproduce.py` to see how a tiny CPU model and `--collect-reproducibles` behave before writing the skills.",
        "Batch 2, mining the replykit flag veins. I've read the help for all six flag groups. Next I'm reading the rest of `main.py`: batch sizing, the trial loop, and the save/upload flow. That shows which flags make a run non-interactive so the ver",
        "Batch 3, flags vein: debugging. Before I write the skill, I'm checking how `--print-debug-information` behaves in the box. I'm running it with a model name that doesn't exist, so it should print the debug block and then fail at model load i",
        "Still on the mining batch: the first tiny-model run stopped at argument parsing, saying `--study-checkpoint-dir` expected one argument. I'm retrying with `--flag=value` syntax to see whether the parser needs that form.",
        "Batch 2 has five veins: the reproducibility flags, the response-generation flags, README.md, docs/migration_v1_to_v2.md and playbooks/readme-manual.md. First I'm reading the `replykit --help` text for these flags, since that part was cut off",
    ];

    /// A real Opus 5.5 reply to this loop's prompt over OpenRouter (one
    /// direct call, 2026-12-17, batch-3 state of the 14:01 run): a fenced
    /// JSON step with a command and done=false.
    const OPUS_FENCED_STEP: &str = "```json\n{\"say\": \"Batch 3, debugging vein: the --print-debug-information block is in main.py. Next I'm searching the source for --print-residual-geometry and every other debug-information use, so I can see what each flag prints and when.\", \"run\": \"cd /cartridge && grep -rn 'print_residual_geometry\\\\|print_debug_information\\\\|residual.geometry\\\\|residual_geometry' src config.default.toml docs | head -50\", \"done\": false}\n```";

    /// The old loop's verdict on a reply with nothing to run (what ended
    /// the recorded batches): coop's step says done, so the batch ended.
    fn old_loop_ends(text: &str) -> bool {
        let st = match coop::parse_reply(text) {
            Some((say, run, done)) => coop::Step { say, run, done, model: String::new(), simulated: false },
            None => coop::Step { say: text.into(), run: None, done: true, model: String::new(), simulated: false },
        };
        st.run.is_none() && st.done
    }

    #[test]
    fn recorded_progress_lines_never_end_a_batch() {
        for line in RECORDED_END_LINES {
            // As the bare text it was (no JSON object): the old loop ended
            // the batch; now it is not a step, so a note and the step again,
            // and fail loud only on a repeat right after that note.
            assert!(old_loop_ends(line), "the recorded premature end: {line}");
            let r = read_step(line, "m".into());
            assert!(!r.json && !r.said_done && r.st.run.is_none());
            assert_eq!(step_end(&r, false), StepEnd::NotAStep, "{line}");
            assert_eq!(step_end(&r, true), StepEnd::Fail);
            // As a JSON say with no command and no `done`: coop defaults
            // done to true; the model never said it. Keep going.
            let j = serde_json::json!({ "say": line }).to_string();
            assert!(old_loop_ends(&j));
            let r = read_step(&j, "m".into());
            assert!(r.json && !r.said_done && r.st.done, "coop's parse is unchanged");
            assert_eq!(step_end(&r, false), StepEnd::KeepGoing);
            let j = serde_json::json!({ "say": line, "run": null, "done": false }).to_string();
            assert_eq!(step_end(&read_step(&j, "m".into()), true), StepEnd::KeepGoing);
        }
        // The model's own finish still ends it, fenced or bare, as before.
        let fin = "```json\n{\"say\": \"Batch 3 tally: 1 vein read, 2 skills written.\", \"run\": null, \"done\": true}\n```";
        let r = read_step(fin, "m".into());
        assert!(r.json && r.said_done && r.st.run.is_none());
        assert_eq!(step_end(&r, true), StepEnd::Finished);
        assert_eq!(step_end(&read_step("{\"say\":\"tally\",\"done\":true}", "m".into()), false), StepEnd::Finished);
        // The real Opus fenced step parses to its command (coop's parser).
        let r = read_step(OPUS_FENCED_STEP, "m".into());
        assert!(r.json && !r.said_done);
        assert_eq!(r.st.run.as_deref(), Some("cd /cartridge && grep -rn 'print_residual_geometry\\|print_debug_information\\|residual.geometry\\|residual_geometry' src config.default.toml docs | head -50"));
        // read_step's step is exactly coop's (say, run, done) for any reply.
        for t in RECORDED_END_LINES.iter().copied().chain([fin, OPUS_FENCED_STEP, "{\"say\":\"x\",\"run\":\"ls\",\"done\":true}", "<｜DSML｜ calls>"]) {
            let r = read_step(t, "m".into());
            match coop::parse_reply(t) {
                Some((say, run, done)) => assert_eq!((r.st.say, r.st.run, r.st.done), (say, run, done)),
                None => assert_eq!((r.st.run, r.st.done), (None, true)),
            }
        }
        assert!(NOT_A_STEP_NOTE.contains("exactly one JSON object") && NOT_A_STEP_NOTE.contains("done=true"));
    }

    fn or_reply(content: &str) -> (u16, serde_json::Value) {
        (200, serde_json::json!({ "model": "anthropic/claude-opus-5.5", "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": content } }], "usage": { "prompt_tokens": 100, "completion_tokens": 10, "cost": 0.00001 } }))
    }

    fn or_step(say: &str, run: Option<&str>, done: bool) -> (u16, serde_json::Value) {
        or_reply(&serde_json::json!({ "say": say, "run": run, "done": done }).to_string())
    }

    /// The real wet path of an OpenRouter run with tools off (the default):
    /// a real local box, the real `mine_lens` and `p2_batch`, the real
    /// OpenRouter client against a local stand-in that answers with
    /// `replies`. Returns the requests it got, the end and the miner log.
    async fn or_mine(tag: &str, replies: Vec<(u16, serde_json::Value)>) -> (Rig, Vec<serde_json::Value>, BatchEnd, Vec<String>) {
        use super::super::openrouter::{self as orr, tests as ot};
        let r = rig(tag, 1).await;
        r.miner.set_modes(false, false, false, 0);
        let fake = Arc::new(ot::Fake { replies: std::sync::Mutex::new(replies), chat_bodies: std::sync::Mutex::new(vec![]) });
        let base = ot::serve(fake.clone()).await;
        let run = Arc::new(ot::run_on(&base, None));
        let refused = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let end = orr::test_scope(orr::TestScope { run: Some(run.clone()), refused: refused.clone() }, r.mine()).await;
        assert_eq!(refused.load(Ordering::SeqCst), 0, "no Claude entry point on an OpenRouter run");
        let bodies = fake.chat_bodies.lock().unwrap().clone();
        assert_eq!(run.ledger().total.calls as usize, bodies.len());
        let log = r.miner.status().await.log.clone();
        (r, bodies, end, log)
    }

    fn user_of(b: &serde_json::Value) -> String {
        b["messages"][1]["content"].as_str().unwrap_or("").to_string()
    }

    const WRITE_SKILL: &str = "mkdir -p \"$OUT_DIR/skills/dbg-info/scripts\" && printf -- '---\\nname: dbg-info\\ndescription: Print debug information. Use when debugging.\\nmetadata:\\n  skillbridge-vein: docs/v0.md\\n---\\nbody\\n' > \"$OUT_DIR/skills/dbg-info/SKILL.md\" && printf '#!/usr/bin/env bash\\nset -e\\nuname -s | grep -q .\\n' > \"$OUT_DIR/skills/dbg-info/scripts/verify.sh\"";

    /// The premature end, reproduced with the recorded batch-3 replies: two
    /// steps that ran, then the recorded progress line (bare text, nothing
    /// to run). The old loop ended the batch there (3 calls, 0 skills, "no
    /// new skills"). Now the progress line gets one note, the model goes on,
    /// writes its skill and finishes with its own done=true.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openrouter_batch_goes_on_past_a_recorded_progress_line() {
        let replies = vec![
            or_step("Batch 3, vein flags:replykit/debugging. README Usage step: run `replykit` (installed at .dos/bin/replykit). First I'll read the help text for the Debugging flags, then check the source for what they do.", Some("ls"), false),
            or_step("Batch 3, debugging vein: reading what --print-debug-information does in main.py (around line 282) and its config field, so I can tell whether it runs without a model download.", Some("echo read-main"), false),
            or_reply(RECORDED_END_LINES[2]),
            or_step("Writing the debugging skill.", Some(WRITE_SKILL), false),
            or_step("Batch 3 tally: 1 vein read, 1 skill written.", None, true),
        ];
        let (r, bodies, end, log) = or_mine("be-prose", replies).await;
        assert_eq!(end, BatchEnd::Done);
        assert_eq!(bodies.len(), 5, "the batch went on past the progress line (the old loop stopped at 3)");
        assert!(user_of(&bodies[3]).contains(NOT_A_STEP_NOTE), "the note went back to the model");
        assert!(user_of(&bodies[3]).contains("$ echo read-main"), "its history is intact");
        assert!(r.out.join("dbg-info").join("SKILL.md").is_file(), "the skill-writing step was reached");
        assert!(log.iter().any(|l| l.contains("was not one JSON step")), "{log:?}");
        assert!(!log.iter().any(|l| l.contains("step cap")), "{log:?}");
        r.cleanup().await;
    }

    /// The same, with the recorded line as a JSON say that has no command
    /// and no `done` (coop reads it as done): keep going, not finished. A
    /// command beside done=true runs and the model sees its output first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openrouter_batch_ends_only_on_the_models_own_finish() {
        let replies = vec![
            or_reply(&serde_json::json!({ "say": RECORDED_END_LINES[0] }).to_string()),
            or_step("Running the verify once, then the tally.", Some("echo verify-ran"), true),
            or_step("Writing the skill.", Some(WRITE_SKILL), false),
            or_reply("```json\n{\"say\": \"Batch 1 tally: 1 vein read, 1 skill written.\", \"run\": null, \"done\": true}\n```"),
            or_step("never asked for", Some("echo no"), false),
        ];
        let (r, bodies, end, log) = or_mine("be-json", replies).await;
        assert_eq!(end, BatchEnd::Done);
        assert_eq!(bodies.len(), 4, "the finish ended it; nothing after");
        assert!(user_of(&bodies[1]).contains("Keep going on your own"));
        assert!(user_of(&bodies[2]).contains("$ echo verify-ran\nexit 0\nverify-ran"), "a command beside done=true ran and its output went back");
        assert!(r.out.join("dbg-info").join("SKILL.md").is_file());
        assert!(!log.iter().any(|l| l.contains("P2 error")), "{log:?}");
        r.cleanup().await;
    }

    /// A progress line again right after the note fails loud (an error, not
    /// a finished batch); nothing past it is asked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openrouter_progress_line_twice_in_a_row_fails_loud() {
        let replies = vec![or_reply(RECORDED_END_LINES[3]), or_reply(RECORDED_END_LINES[4]), or_step("never asked for", Some("ls"), false)];
        let (r, bodies, _end, log) = or_mine("be-twice", replies).await;
        assert_eq!(bodies.len(), 2, "{log:?}");
        assert!(log.iter().any(|l| l.contains("P2 error: model_step_protocol")), "{log:?}");
        r.cleanup().await;
    }

    /// The turn budget is an agent session's (TOOLS_MAX_TURNS), not 14: the
    /// DeepSeek runs' batches ended at exactly 14 calls with no skill
    /// (dsml smoke log: "14 call(s)"; live 13:48 run: 14). A batch that
    /// works past 14 steps now reaches its finish; one that never finishes
    /// stops at the cap and says so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openrouter_batch_gets_the_agent_session_turn_budget() {
        let mut replies: Vec<_> = (0..16).map(|i| or_step(&format!("Reading part {i}."), Some("true"), false)).collect();
        replies.push(or_step("Writing the skill.", Some(WRITE_SKILL), false));
        replies.push(or_step("Tally: 1 vein, 1 skill.", None, true));
        let (r, bodies, end, log) = or_mine("be-budget", replies).await;
        assert_eq!(end, BatchEnd::Done);
        assert_eq!(bodies.len(), 18, "past the old 14-step cap");
        assert!(r.out.join("dbg-info").join("SKILL.md").is_file());
        r.cleanup().await;
        let replies: Vec<_> = (0..TOOLS_MAX_TURNS + 3).map(|i| or_step(&format!("Reading part {i}."), Some("true"), false)).collect();
        let (r, bodies, _end, log2) = or_mine("be-cap", replies).await;
        assert_eq!(bodies.len(), TOOLS_MAX_TURNS, "the agent session's cap");
        assert!(log2.iter().any(|l| l.contains(&format!("batch hit its {TOOLS_MAX_TURNS}-step cap"))), "{log2:?}");
        let _ = log;
        r.cleanup().await;
    }

    /// A flag-only CLI (one `options:` heading, no subcommands, 10 flags).
    const FLAT_HELP: &str = "@@BIN tune\nusage: tune [-h] [--model str] ...\n\noptions:\n  -h, --help            show this help message and exit\n  --model str           Model id.\n  --dtypes list[str]    Dtypes to try.\n  --quantization {NONE,BNB_4BIT}\n                        Quantization.\n  --batch-size int      Batch size.\n  --n-trials int        Trials.\n  --seed {int,null}     Seed.\n  --save-directory {str,null}\n                        Where to save.\n  --upload-repo-id {str,null}\n                        Repo.\n  --offload-outputs-to-cpu, --no-offload-outputs-to-cpu\n                        Offload.\n";

    /// The model-grouping path: ONE call whose prompt lists every flag; a
    /// valid reply becomes the groups; an invalid one falls back loudly; a
    /// saved grouping and REA-style help make no call at all.
    #[tokio::test]
    async fn flag_veins_model_grouping_path() {
        use std::sync::Mutex as M;
        let prompts: Arc<M<Vec<String>>> = Arc::new(M::new(vec![]));
        let reply = "{\"groups\":[{\"name\":\"Model loading\",\"flags\":[\"--model\",\"--dtypes\",\"--quantization\"]},{\"name\":\"Optimization\",\"flags\":[\"--batch-size\",\"--n-trials\",\"--seed\",\"--offload-outputs-to-cpu\",\"--no-offload-outputs-to-cpu\"]},{\"name\":\"Export\",\"flags\":[\"--save-directory\",\"--upload-repo-id\"]}]}";
        let ask = |r: &'static str| {
            let prompts = prompts.clone();
            move |p: String| {
                prompts.lock().unwrap().push(p);
                async move { Ok::<String, String>(r.to_string()) }
            }
        };
        let (g, log) = group_flags(FLAT_HELP, &[], ask(reply)).await;
        assert_eq!(prompts.lock().unwrap().len(), 1, "one model call");
        let p = prompts.lock().unwrap()[0].clone();
        for f in ["--model", "--seed", "--upload-repo-id", "--no-offload-outputs-to-cpu"] {
            assert!(p.contains(f), "the prompt lists {f}");
        }
        assert_eq!(g.iter().map(|x| (x.vein().path, x.flags.len(), x.source.clone())).collect::<Vec<_>>(), vec![("flags:tune/model-loading".to_string(), 3, "model".to_string()), ("flags:tune/optimization".to_string(), 5, "model".to_string()), ("flags:tune/export".to_string(), 2, "model".to_string())]);
        assert!(log[0].contains("grouped by one model call into 3 flag veins"), "{log:?}");
        // The saved surface's grouping still fits: reused, no call.
        let (g2, log2) = group_flags(FLAT_HELP, &g, ask("unused")).await;
        assert_eq!((g2.clone(), prompts.lock().unwrap().len()), (g.clone(), 1));
        assert!(log2[0].contains("kept the saved surface's 3 flag groups (model)"));
        // An invalid grouping (a flag twice, one missing) is not repaired:
        // in-order groups, logged loud. A failed call does the same.
        let bad = "{\"groups\":[{\"name\":\"A\",\"flags\":[\"--model\",\"--model\"]},{\"name\":\"B\",\"flags\":[\"--seed\"]}]}";
        let (g3, log3) = group_flags(FLAT_HELP, &[], ask(bad)).await;
        assert_eq!(g3.iter().map(|x| (x.flags.len(), x.source.as_str())).collect::<Vec<_>>(), vec![(8, "in-order"), (2, "in-order")]);
        assert!(log3[0].contains("FLAG GROUPING FAILED") && log3[0].contains("--model is in more than one group"), "{log3:?}");
        let (g4, log4) = group_flags(FLAT_HELP, &[], |_p: String| async { Err::<String, String>("OpenRouter usage limit reached".into()) }).await;
        assert_eq!(g4.len(), 2);
        assert!(log4[0].contains("FLAG GROUPING FAILED (OpenRouter usage limit reached)"));
        // REA-style help (subcommands): nothing detected, no call.
        let n = prompts.lock().unwrap().len();
        let rea = "@@BIN rea\nUsage: rea <command>\n\nCommands:\n  scan    Scan\n  info    Info\n\nOptions:\n  --a  a\n  --b  b\n  --c  c\n  --d  d\n  --e  e\n  --f  f\n  --g  g\n  --h2  h\n";
        let (g5, log5) = group_flags(rea, &[], ask(reply)).await;
        assert!(g5.is_empty() && log5.is_empty());
        assert_eq!(prompts.lock().unwrap().len(), n);
        assert_eq!(help_veins(rea).len(), 3, "REA's help veins are as before");
    }

    #[test]
    fn help_veins_and_tags() {
        let cart = tmp("dry");
        std::fs::write(cart.join("package.json"), r#"{"name":"@x/tool","bin":{"tool":"cli.js","bad name":"x"}}"#).unwrap();
        assert_eq!(declared_bins(&cart), vec!["tool".to_string()]);
        assert!(dry_scan_script(&declared_bins(&cart)).contains("emit \"$n\"; done"));
        let scan = "@@BIN tool\nCommands:\n  scan   Scan a file\n  report Make a report\n@@GEAR ghidra\n";
        let v = help_veins(scan);
        let paths: Vec<&str> = v.iter().map(|x| x.path.as_str()).collect();
        assert_eq!(paths, vec!["help:tool", "tool scan", "tool report"]);
        // A command a wet skill already shows isn't mined again.
        assert!(covered(&v[1], "run `tool scan app.apk`"));
        assert!(!covered(&v[2], "run `tool scan app.apk`"));
        // Whole command tokens only: `rea inspect` is not covered by text
        // that only shows `rea inspect-macho` (or `rea inspector`).
        let cmd = |p: &str| Vein { kind: "command".into(), path: p.into(), title: String::new() };
        assert!(!covered(&cmd("rea inspect"), "run `rea inspect-macho app` then rea inspector x"));
        assert!(covered(&cmd("rea inspect"), "run `rea inspect app`"));
        assert!(covered(&cmd("rea inspect"), "rea inspect\n"));
        assert!(covered(&cmd("rea inspect"), "\"$REA\" x; rea inspect --json"));
        assert!(!covered(&cmd("rea inspect"), "prea inspect app"));
        assert!(!covered(&cmd("rea compare"), "rea compare-artifacts rea compare_x"));
        assert!(mentions_command("a rea trace b", "rea trace"));
        assert!(!mentions_command("", "rea trace"));
        // A dry skill that took a wet skill's name is renamed, and tagged dry.
        let out = cart.join("out");
        std::fs::create_dir_all(out.join("scan-file")).unwrap();
        std::fs::write(out.join("scan-file/SKILL.md"), "---\nname: scan-file\ndescription: d\n---\nbody").unwrap();
        let n = tag_new(&out, &["scan-file".to_string()], "dry", &["scan-file".to_string()]);
        assert_eq!(n, vec!["scan-file-use".to_string()]);
        let f = parse_front(&std::fs::read_to_string(out.join("scan-file-use/SKILL.md")).unwrap());
        assert_eq!(f.name, "scan-file-use");
        assert_eq!(kind_of(&f), "dry");
        assert_eq!(veins_file(&cart, "tool", "dry").file_name().unwrap(), "tool.dry-veins.json");
        assert_eq!(veins_file(&cart, "tool", "wet").file_name().unwrap(), "tool.veins.json");
    }

    #[test]
    fn dry_grounding_rejects_what_wet_and_source_dont_hold() {
        let cart = tmp("ground");
        std::fs::create_dir_all(cart.join("src")).unwrap();
        std::fs::write(cart.join("src/cli.ts"), "program.option('--depth <n>')\n").unwrap();
        let wet = cart.join("wet/scan-apk");
        std::fs::create_dir_all(&wet).unwrap();
        std::fs::write(wet.join("SKILL.md"), "---\nname: scan-apk\ndescription: d\n---\n## Steps\n`tool scan <apk> --json`\n").unwrap();
        let mut m = std::collections::HashMap::new();
        m.insert("scan-apk".to_string(), wet.clone());
        let g = Grounder::new(m, "@@BIN tool\nCommands:\n  scan  Scan\n".into(), vec!["tool".into()], cart.clone());
        let ok = "---\nname: what-does-this-apk-do\ndescription: d\nmetadata:\n  skillbridge-kind: dry\n  skillbridge-wet: scan-apk\n---\n## Prompts\nWhat does this APK do? Use --anything here\n## Steps\n```\ntool scan <apk> --json --depth 2 | jq .\n```\n## Output\nPermissions: 12\n";
        assert_eq!(g.check(ok), Ok(vec!["scan-apk".to_string()]));
        let made_up = ok.replace("--depth 2", "--deep");
        assert!(g.check(&made_up).unwrap_err().contains("`--deep`"));
        let bad_sub = ok.replace("tool scan", "tool analyze");
        assert!(g.check(&bad_sub).unwrap_err().contains("`tool analyze`"));
        let no_wet = ok.replace("  skillbridge-wet: scan-apk\n", "");
        assert!(g.check(&no_wet).is_err());
        let ghost = ok.replace("skillbridge-wet: scan-apk", "skillbridge-wet: nope");
        assert!(g.check(&ghost).unwrap_err().contains("nope"));
    }

    /// QDRY: the dry skill's own bundled files, its wet skills' files and
    /// the files its own code writes are grounded; invented commands, flags
    /// and paths are still rejected. Shapes from the live rejections
    /// (`scripts/run.sh`, `assets/show_manifest.py`, `replykit.log`,
    /// `torch-debug.txt`), on a generic cartridge.
    #[test]
    fn dry_grounding_takes_its_own_and_its_wet_skills_files() {
        let cart = tmp("ground-own");
        std::fs::create_dir_all(cart.join("src")).unwrap();
        std::fs::write(cart.join("src/cli.py"), "#!/usr/bin/env python3\nparser.add_argument('--depth')\nparser.add_argument('--print-debug-info')\n").unwrap();
        let wet = cart.join("wet/scan-apk");
        std::fs::create_dir_all(wet.join("scripts")).unwrap();
        std::fs::write(wet.join("SKILL.md"), "---\nname: scan-apk\ndescription: d\n---\n## Steps\n`tool scan <apk> --json`\n").unwrap();
        std::fs::write(wet.join("scripts/verify.sh"), "tool scan a.apk --json\n").unwrap();
        std::fs::write(wet.join("scripts/show_manifest.py"), "print(1)\n").unwrap();
        let mut m = std::collections::HashMap::new();
        m.insert("scan-apk".to_string(), wet.clone());
        let g = Grounder::new(m, "@@BIN tool\nCommands:\n  scan  Scan\n".into(), vec!["tool".into()], cart.clone());
        // The run's /out is not in the cartridge source.
        let own = tmp("ground-own-out").join("skills/what-does-this-apk-do");
        std::fs::create_dir_all(own.join("scripts")).unwrap();
        std::fs::create_dir_all(own.join("assets")).unwrap();
        std::fs::write(own.join("scripts/run.sh"), "#!/usr/bin/env bash\nset -euo pipefail\nW=${OUT_DIR:-/out}/x\ntool scan \"$1\" --json --print-debug-info > \"$W/torch-debug.txt\" 2>&1 | tee -a scan.log\n").unwrap();
        std::fs::write(own.join("assets/show_manifest.py"), "print(1)\n").unwrap();
        let md = "---\nname: what-does-this-apk-do\ndescription: d\nmetadata:\n  skillbridge-kind: dry\n  skillbridge-wet: scan-apk\n---\n## Steps\n```\nbash scripts/run.sh <apk>\npython3 assets/show_manifest.py out.json\ntool scan <apk> --json --depth 2 > run.log\n```\nRead `run.log`, `torch-debug.txt` and `scan.log`. The wet skill's helper is `scan-apk/scripts/show_manifest.py`.\n";
        // Before: every one of these was "not in its wet skills or the source".
        let old = g.check(md).unwrap_err();
        for c in ["scripts/run.sh", "assets/show_manifest.py", "run.log", "torch-debug.txt"] {
            assert!(old.contains(&format!("`{c}`")), "{c}: {old}");
        }
        assert_eq!(g.check_skill(md, Some(&own)), Ok(vec!["scan-apk".to_string()]));
        // A bundled file of the wet skill counts by its own path too.
        assert!(g.check_skill(&md.replace("assets/show_manifest.py", "scripts/show_manifest.py"), Some(&own)).is_ok());
        // Still rejected: invented flags, subcommands, programs and paths.
        for (from, to, why) in [
            ("--depth 2", "--deep 2", "`--deep`"),
            ("tool scan <apk> --json --depth", "tool analyze <apk> --json --depth", "`tool analyze`"),
            ("bash scripts/run.sh", "bash scripts/go.sh", "`scripts/go.sh`"),
            ("python3 assets/show_manifest.py", "python3 assets/made_up.py", "`assets/made_up.py`"),
            ("Read `run.log`", "Read `other.log`", "`other.log`"),
            ("Read `run.log`", "Run `tool-helper`", "`tool-helper`"),
            ("`scan-apk/scripts/show_manifest.py`", "`scan-apk/scripts/nope.py`", "`scan-apk/scripts/nope.py`"),
        ] {
            let bad = md.replace(from, to);
            assert_ne!(bad, md);
            let e = g.check_skill(&bad, Some(&own)).unwrap_err();
            assert!(e.contains(why), "{why}: {e}");
        }
        // The text of its own files never grounds a command or flag.
        std::fs::write(own.join("scripts/run.sh"), "tool scan \"$1\" --deep 2 > run.log\n").unwrap();
        assert!(g.check_skill(&md.replace("--depth 2", "--deep 2"), Some(&own)).unwrap_err().contains("`--deep`"));
        // Without its folder: exactly the old check.
        assert_eq!(g.check_skill(md, None), g.check(md));
        // Another skill's folder name doesn't make a path its own.
        assert!(g.check_skill(&md.replace("`scan-apk/scripts/show_manifest.py`", "`other-skill/scripts/run.sh`"), Some(&own)).is_err());
    }

    /// QDRY offline check on read-only copies (no model, no box):
    /// SB_QDRY_ROOT holds copies of `.skill-library` (real), the shadow
    /// `SB_QDRY_LIB` and `.dos/run-config`; SB_QDRY_CART a copy of the
    /// cartridge; SB_QDRY_DRAFTS optional dry drafts (one folder each).
    #[test]
    #[ignore]
    fn qdry_offline_scan() {
        let (Ok(root), Ok(shadow), Ok(cart), Ok(out)) = (std::env::var("SB_QDRY_ROOT"), std::env::var("SB_QDRY_LIB"), std::env::var("SB_QDRY_CART"), std::env::var("SB_QDRY_OUT")) else { return };
        let root = PathBuf::from(root);
        let slug = std::env::var("SB_QDRY_SLUG").unwrap_or_default();
        let mut rep = String::new();
        let dirs = |lib: &Path| -> Vec<(String, PathBuf)> {
            let mut v: Vec<(String, PathBuf)> = std::fs::read_dir(lib.join(SKILLS)).map(|r| r.flatten().map(|e| (e.file_name().to_string_lossy().to_string(), e.path())).filter(|(_, p)| p.join("SKILL.md").is_file()).collect()).unwrap_or_default();
            v.sort();
            v
        };
        let old_precheck = |d: &Path| -> Vec<String> {
            let mut r = super::super::safety::static_scan_with(d, &super::super::safety::skill_write_ok(d));
            r.extend(super::super::safety::injection_scan(&std::fs::read_to_string(d.join("SKILL.md")).unwrap_or_default()));
            r
        };
        // 1. safety: real library and shadow, old vs new pre-check.
        for lib in [LIBRARY_DIR.to_string(), shadow.clone()] {
            with_lib(&lib, || {
                let ds = dirs(&root.join(&lib));
                let (mut old_n, mut new_n, mut q) = (0, 0, 0);
                let mut changed = vec![];
                for (n, d) in &ds {
                    let md = std::fs::read_to_string(d.join("SKILL.md")).unwrap_or_default();
                    if status_of(&parse_front(&md)) == "quarantined" {
                        q += 1;
                    }
                    let (o, nw) = (old_precheck(d), super::super::safety::precheck(d));
                    old_n += usize::from(!o.is_empty());
                    new_n += usize::from(!nw.is_empty());
                    if o != nw {
                        changed.push(format!("  {n}: old {o:?} -> new {nw:?}"));
                    }
                }
                rep.push_str(&format!("SAFETY {lib}: skills {} | status quarantined {q} | pre-check flags old {old_n} new {new_n} | changed {}\n{}\n", ds.len(), changed.len(), changed.join("\n")));
            });
        }
        // 2. grounding on the shadow: every dry skill, old vs new; then drafts.
        with_lib(&shadow, || {
            let lib = root.join(&shadow);
            let help = std::fs::read_to_string(lib.join(REPORTS).join(format!("{slug}.surface.json"))).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).and_then(|v| v.get("help").and_then(|h| h.as_str()).map(str::to_string)).unwrap_or_default();
            let bins: Vec<String> = help.lines().filter_map(|l| l.strip_prefix("@@BIN ")).map(|b| b.trim().to_string()).collect();
            let empty = root.join("qdry-empty-out");
            let _ = std::fs::create_dir_all(&empty);
            let g = Grounder::new(wet_skills(&root, &slug, &empty), help, bins.clone(), PathBuf::from(&cart));
            rep.push_str(&format!("GROUNDING {shadow}: bins {bins:?}, wet skills {}\n", g.wet.len()));
            let (mut ok_old, mut ok_new, mut n) = (0, 0, 0);
            for (name, d) in dirs(&lib) {
                let md = std::fs::read_to_string(d.join("SKILL.md")).unwrap_or_default();
                if kind_of(&parse_front(&md)) != "dry" {
                    continue;
                }
                n += 1;
                let (o, nw) = (g.check(&md), g.check_skill(&md, Some(&d)));
                ok_old += usize::from(o.is_ok());
                ok_new += usize::from(nw.is_ok());
                if o.is_ok() != nw.is_ok() || nw.is_err() {
                    rep.push_str(&format!("  {name}: old {o:?} | new {nw:?}\n"));
                }
            }
            rep.push_str(&format!("  library dry skills {n}: grounded old {ok_old}, new {ok_new}\n"));
            let left = dry_veins(&root, &slug, &empty, &g);
            rep.push_str(&format!("  wet skills with no dry skill: {} {:?}\n", left.len(), left.iter().map(|v| v.path.trim_start_matches("wet:")).collect::<Vec<_>>()));
            if let Ok(dd) = std::env::var("SB_QDRY_DRAFTS") {
                rep.push_str(&format!("DRAFTS {dd}\n"));
                let mut ds: Vec<PathBuf> = std::fs::read_dir(&dd).map(|r| r.flatten().map(|e| e.path()).filter(|p| p.join("SKILL.md").is_file()).collect()).unwrap_or_default();
                ds.sort();
                for d in ds {
                    let md = std::fs::read_to_string(d.join("SKILL.md")).unwrap_or_default();
                    rep.push_str(&format!("  {}: old {:?} | new {:?}\n", d.file_name().unwrap_or_default().to_string_lossy(), g.check(&md), g.check_skill(&md, Some(&d))));
                }
            }
        });
        std::fs::write(&out, &rep).unwrap();
        println!("{rep}");
    }

    #[test]
    fn written_names_reads_redirects_tee_and_output_flags() {
        let d = tmp("written");
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(d.join("scripts/run.sh"), "a > x.txt 2>&1\nb >> \"$W/y.log\"\nc 2> err.txt\nd | tee -a t1.txt t2.txt | grep q\ne -o o.json --output=p.json --output q.json\n").unwrap();
        let w = written_names("```\nf &> z.out\n```\n`g > not-code.txt`\n", &d);
        for n in ["x.txt", "y.log", "err.txt", "t1.txt", "t2.txt", "o.json", "p.json", "q.json", "z.out"] {
            assert!(w.iter().any(|x| x == n), "{n}: {w:?}");
        }
        assert!(!w.iter().any(|x| x == "not-code.txt" || x == "q" || x == "&1"), "{w:?}");
    }

    #[test]
    fn play_gets_the_cartridge_skills() {
        let root = tmp("stage");
        let lib = root.join(lib_dir()).join(SKILLS);
        for (n, kind, st) in [("a-wet", "wet", "pass"), ("b-dry", "dry", "pass"), ("c-bad", "dry", "fail")] {
            std::fs::create_dir_all(lib.join(n).join("scripts")).unwrap();
            std::fs::write(lib.join(n).join("scripts/verify.sh"), "tool x").unwrap();
            std::fs::write(lib.join(n).join("SKILL.md"), format!("---\nname: {n}\ndescription: d\nmetadata:\n  skillbridge-cartridge: tool\n  skillbridge-kind: {kind}\n  skillbridge-verified: {st}\n---\nb")).unwrap();
        }
        let cart = root.join("box");
        assert_eq!(stage_for_play(&root, "tool", &cart), 2);
        assert!(cart.join(".dos/skills/b-dry/scripts/verify.sh").is_file());
        assert!(!cart.join(".dos/skills/c-bad").exists());
    }

    #[test]
    fn fix_log_records_fail_then_pass() {
        assert_eq!(mst(1_765_512_000_000), "2025-12-11 21:00 MST");
        assert_eq!(mst(0), "1969-12-31 17:00 MST");
        let root = tmp("fixlog");
        let dir = root.join(lib_dir()).join(SKILLS).join("rea-x");
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("scripts/verify.sh"), "rea x --bad\n").unwrap();
        std::fs::write(dir.join("SKILL.md"), "---\nname: rea-x\ndescription: d\nmetadata:\n  skillbridge-cartridge: rea\n  skillbridge-kind: dry\n  skillbridge-verified: fail\n  skillbridge-fail: \"verify.sh exit 2: unknown flag --bad\"\n  skillbridge-fail-at: \"1765512000000\"\n---\n## Steps\nrea x --bad\n").unwrap();
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/verify.log"), "error: unknown flag --bad\n").unwrap();
        snapshot_failure(&dir);
        // Edit in the Workbench: the failure is remembered, status resets.
        write_skill(&root, "rea-x", "---\nname: rea-x\ndescription: d\n---\n## Steps\nrea x --good\n").unwrap();
        let f = parse_front(&std::fs::read_to_string(dir.join("SKILL.md")).unwrap());
        assert_eq!(meta(&f, "skillbridge-last-fail"), Some("verify.sh exit 2: unknown flag --bad"));
        assert!(fixes(&root).is_empty(), "no fix until SkillBridge proves it");
        // SkillBridge proves it.
        std::fs::write(dir.join("scripts/verify.sh"), "rea x --good\n").unwrap();
        let mut f = f;
        set_meta(&mut f, "skillbridge-verified", "pass");
        set_meta(&mut f, "skillbridge-proof", "scripts/verify.sh exit 0");
        std::fs::write(dir.join("SKILL.md"), render_front(&f)).unwrap();
        let k = library(&root).into_iter().find(|k| k.name == "rea-x").unwrap();
        assert_eq!(k.fixes, vec!["F101".to_string()]);
        let log = fixes(&root);
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].skill, "rea-x");
        assert_eq!(log[0].problem, "verify.sh exit 2: unknown flag --bad");
        let md = read_fix(&root, "f101").unwrap();
        assert!(md.contains("- rea x --bad") && md.contains("+ rea x --good"), "{md}");
        assert!(md.contains("first failed 2025-12-11 21:00 MST"));
        assert!(dir.join("assets/before-F101/SKILL.md").is_file());
        // Read again: nothing new. A second fix counts up.
        assert!(record_fixes(&root).is_empty());
        let mut f = parse_front(&std::fs::read_to_string(dir.join("SKILL.md")).unwrap());
        set_meta(&mut f, "skillbridge-last-fail", "timed out");
        std::fs::write(dir.join("SKILL.md"), render_front(&f)).unwrap();
        assert_eq!(record_fixes(&root), vec!["F102".to_string()]);
        let cart = root.join("box");
        stage_for_play(&root, "rea", &cart);
        assert!(cart.join(".dos/fixes/F102-rea-x.md").is_file());
        assert_eq!(fixes(&root).len(), 2, "the library migration must never touch the fix log");
        assert!(fix_notes(&root, "rea-x").contains("PAST FIX F102"));
    }

    #[test]
    fn spec_names() {
        assert_eq!(spec_name("Render Diagram!"), "render-diagram");
        assert_eq!(spec_name("--a__b--"), "a-b");
        assert_eq!(spec_name(""), "skill");
        assert!(spec_name(&"x".repeat(90)).len() <= 64);
    }

    #[test]
    fn front_matter_round_trip() {
        let md = "---\nname: render\ndescription: >\n  Render a diagram.\n  Use when drawing.\nlicense: MIT\nmetadata:\n  author: x\n---\n# Body\nVerified: PASS\n";
        let f = parse_front(md);
        assert_eq!(f.name, "render");
        assert_eq!(f.description, "Render a diagram. Use when drawing.");
        assert_eq!(meta(&f, "author"), Some("x"));
        assert_eq!(status_of(&f), "pass");
        let back = parse_front(&render_front(&f));
        assert_eq!(back.description, f.description);
        assert!(back.other.iter().any(|o| o.starts_with("license")));
    }

    #[test]
    fn assay_fixes_name_and_moves_example() {
        let d = tmp("assay");
        let s = d.join("My_Skill");
        std::fs::create_dir_all(s.join("example")).unwrap();
        std::fs::write(s.join("SKILL.md"), "---\nname: My Skill\ndescription: Does a thing. Use when you need it.\n---\nSee example/out.txt\nVerified: FAIL\n").unwrap();
        let n = assay(&s, "cart", Some("docs/x.md")).unwrap();
        assert_eq!(n, "my-skill");
        let f = parse_front(&std::fs::read_to_string(d.join("my-skill/SKILL.md")).unwrap());
        assert_eq!(f.name, "my-skill");
        assert_eq!(meta(&f, "skillbridge-verified"), Some("fail"));
        assert_eq!(meta(&f, "skillbridge-cartridge"), Some("cart"));
        assert!(d.join("my-skill/assets/examples").is_dir());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn prospect_finds_hidden_shipped_skills_and_docs() {
        let d = tmp("prospect");
        std::fs::create_dir_all(d.join(".agents/skills/fix-bug")).unwrap();
        std::fs::write(d.join(".agents/skills/fix-bug/SKILL.md"), "---\nname: fix-bug\ndescription: Fix. Use when broken.\n---\n").unwrap();
        std::fs::create_dir_all(d.join("docs")).unwrap();
        std::fs::write(d.join("docs/elf-notes.md"), "# ELF notes\n").unwrap();
        std::fs::write(d.join("docs/CHANGELOG.md"), "# no\n").unwrap();
        std::fs::create_dir_all(d.join("node_modules/x")).unwrap();
        std::fs::write(d.join("node_modules/x/SKILL.md"), "---\nname: nope\n---\n").unwrap();
        std::fs::write(d.join("package.json"), r#"{"name":"rea","bin":{"rea":"dist/cli.js"},"scripts":{"test":"x","serve":"node s.js"}}"#).unwrap();
        std::fs::write(d.join("README.md"), "# r").unwrap();
        let v = prospect(&d);
        assert_eq!(v[0].kind, "shipped-skill");
        assert_eq!(v[0].title, "fix-bug");
        assert!(v.iter().any(|x| x.kind == "docs" && x.title == "ELF notes"));
        assert!(!v.iter().any(|x| x.path.contains("CHANGELOG") || x.path.contains("node_modules")));
        assert!(v.iter().any(|x| x.kind == "cli" && x.title == "rea"));
        assert!(v.iter().any(|x| x.kind == "script" && x.title == "npm run serve"));
        assert!(!v.iter().any(|x| x.title == "npm run test"));
        let out = d.join("out-skills");
        let names = take_shipped(&d, &out, "rea", &v);
        assert_eq!(names, vec!["fix-bug".to_string()]);
        let f = parse_front(&std::fs::read_to_string(out.join("fix-bug/SKILL.md")).unwrap());
        assert_eq!(meta(&f, "skillbridge-verified"), Some("shipped"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn run_sh_rules() {
        let root = std::env::temp_dir().join(format!("dos-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("rea-notes");
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("SKILL.md"), "---\nname: rea-notes\ndescription: d\nmetadata:\n  skillbridge-kind: dry\n  skillbridge-wet: elf-notes\n---\n## Steps\n```\nrea elf notes <file> --json\n```\n").unwrap();
        // No run.sh: nothing to check.
        assert_eq!(run_check(&dir), Ok(None));
        let good = "#!/usr/bin/env bash\n# usage: scripts/run.sh <file>\nset -euo pipefail\n[ $# -ge 1 ] || { echo 'usage: scripts/run.sh <file>'; exit 2; }\nout=$(rea elf notes \"$1\" --json)\necho \"$out\"\n";
        std::fs::write(dir.join("scripts/run.sh"), good).unwrap();
        // verify.sh has to run run.sh.
        std::fs::write(dir.join("scripts/verify.sh"), "rea elf notes assets/hello --json | grep -q GNU\n").unwrap();
        assert!(run_check(&dir).unwrap_err().contains("doesn't run scripts/run.sh"));
        std::fs::write(dir.join("scripts/verify.sh"), "bash \"$(dirname \"$0\")/run.sh\" assets/hello | grep -q GNU\n").unwrap();
        assert_eq!(run_check(&dir), Ok(Some("scripts/run.sh <file>".to_string())));
        // A flag the Steps don't show is rejected (dry skills stay grounded).
        std::fs::write(dir.join("scripts/run.sh"), good.replace("--json", "--all")).unwrap();
        assert!(run_check(&dir).unwrap_err().contains("`--all`"));
        // A command the Steps don't show is rejected, even inside $( ).
        std::fs::write(dir.join("scripts/run.sh"), good.replace("echo \"$out\"", "x=$(objdump -x \"$1\")")).unwrap();
        assert!(run_check(&dir).unwrap_err().contains("`objdump`"));
        // A run.sh that runs nothing real is rejected.
        std::fs::write(dir.join("scripts/run.sh"), "#!/usr/bin/env bash\necho hi\n").unwrap();
        assert!(run_check(&dir).unwrap_err().contains("runs nothing real"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A dry skill `tool-scan` of cartridge `tool` in a temp library (with an
    /// optional saved surface); returns its folder.
    fn grounding_skill(tag: &str, steps: &str, run: &str, surface: Option<&str>) -> PathBuf {
        let lib = std::env::temp_dir().join(format!("dos-gr-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&lib);
        let dir = lib.join("skills").join("tool-scan");
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::create_dir_all(lib.join("reports")).unwrap();
        if let Some(s) = surface {
            std::fs::write(lib.join("reports").join("tool.surface.json"), s).unwrap();
        }
        std::fs::write(dir.join("SKILL.md"), format!("---\nname: tool-scan\ndescription: d\nmetadata:\n  skillbridge-kind: \"dry\"\n  skillbridge-wet: \"tool-scan-wet\"\n  skillbridge-cartridge: \"tool\"\n---\n# Scan\n\n## Steps\n{steps}\n")).unwrap();
        std::fs::write(dir.join("scripts/run.sh"), run).unwrap();
        std::fs::write(dir.join("scripts/verify.sh"), "#!/usr/bin/env bash\nset -e\nbash \"$(dirname \"$0\")/run.sh\" assets/x | grep -q ok\n").unwrap();
        dir
    }

    const GR_STEPS: &str = "1. Scan:\n```bash\ntool scan <file> --json\n```\n2. Set `max_depth` in config.toml to bound it.\n";
    const GR_SURFACE: &str = r#"{"slug":"tool","help":"@@BIN tool\nusage: tool [--json] [--deep] [--max-depth N] [--save-dir D] scan <file>","command_help":[],"flag_groups":[{"bin":"tool","flags":["--json","--deep","--max-depth","--save-dir"]}]}"#;

    fn gr_run(body: &str) -> String {
        format!("#!/usr/bin/env bash\n# usage: scripts/run.sh <file>\nset -euo pipefail\n[ $# -ge 1 ] || {{ echo 'usage: scripts/run.sh <file>' >&2; exit 2; }}\n{body}\n")
    }

    #[test]
    fn grounding_ignores_shell_utility_flags() {
        let run = gr_run("OUT=\"${OUT_DIR:-/out}/tool-scan\"\nmkdir -p \"$OUT\"\nrm -rf \"$OUT/old\"\ntool scan \"$1\" --json | tee \"$OUT/scan.json\"\ngrep -E 'ok|done' \"$OUT/scan.json\" >/dev/null\ngrep -q -n ok \"$OUT/scan.json\"\nls -la \"$OUT\"\ncommand -v tool >/dev/null 2>&1 || echo no-tool\ntimeout -k 5 30 tool scan \"$1\" --json > /dev/null");
        for surface in [None, Some(GR_SURFACE)] {
            let dir = grounding_skill("utilflags", GR_STEPS, &run, surface);
            assert_eq!(run_check(&dir), Ok(Some("scripts/run.sh <file>".to_string())), "surface {surface:?}");
            // The old check rejected exactly these shell flags.
            let old = claims(&format!("```\n{run}\n```\n"), &[]);
            assert!(["-p", "-rf", "-E", "-n", "-la"].iter().all(|f| old.iter().any(|c| c == f)), "{old:?}");
        }
    }

    #[test]
    fn grounding_ignores_readlink_pwd_and_substitution_fragments() {
        let run = gr_run("CONFIG=\"$(cd \"$(dirname \"$1\")\" && pwd)/$(basename \"$1\")\"\nREAL=\"$(readlink -f \"$1\")\"\nHERE=$(pwd)\nM=$(python3 -c 'import sys; print(sys.argv[1])' \"$1\")\ntool scan \"$REAL\" --json");
        let dir = grounding_skill("subst", GR_STEPS, &run, Some(GR_SURFACE));
        assert_eq!(run_check(&dir), Ok(Some("scripts/run.sh <file>".to_string())));
    }

    #[test]
    fn grounding_ignores_box_paths_and_variables_set_to_them() {
        let run = gr_run("cd /cartridge\nTOOL=/cartridge/.dos/bin/tool\nBASE=/cartridge/.sb-recipe/wet/config.small.toml\ncommand -v tool >/dev/null 2>&1 && TOOL=tool\n\"$TOOL\" scan \"$1\" --json > /out/tool-scan.json\nls /cartridge/.dos/bin/tool > /dev/null\ncp \"$BASE\" /tmp/cfg.toml");
        let dir = grounding_skill("boxpaths", GR_STEPS, &run, Some(GR_SURFACE));
        assert_eq!(run_check(&dir), Ok(Some("scripts/run.sh <file>".to_string())));
        // A cartridge file (not a box path) is still asked for.
        let dir = grounding_skill("cartfile", GR_STEPS, &gr_run("tool scan /cartridge/docs/secret-mode.md --json"), Some(GR_SURFACE));
        assert!(run_check(&dir).unwrap_err().contains("`/cartridge/docs/secret-mode.md`"));
        // A variable set to something that isn't a box path is still a claim.
        let dir = grounding_skill("cartvar", GR_STEPS, &gr_run("SRC=/opt/elsewhere/tool\ntool scan \"$1\" --json"), Some(GR_SURFACE));
        assert!(run_check(&dir).unwrap_err().contains("`SRC=/opt/elsewhere/tool`"));
    }

    #[test]
    fn grounding_still_requires_cartridge_flags_keys_and_commands() {
        for surface in [None, Some(GR_SURFACE)] {
            // A flag of the cartridge's program the Steps don't show.
            let dir = grounding_skill("deep", GR_STEPS, &gr_run("mkdir -p /out/x\ntool scan \"$1\" --json --deep"), surface);
            assert!(run_check(&dir).unwrap_err().contains("`--deep`"), "{surface:?}");
            // Through a variable holding the program, or after a prefix.
            let dir = grounding_skill("deepvar", GR_STEPS, &gr_run("T=/cartridge/.dos/bin/tool\n\"$T\" scan \"$1\" --json --deep"), surface);
            assert!(run_check(&dir).unwrap_err().contains("`--deep`"));
            let dir = grounding_skill("deeptimeout", GR_STEPS, &gr_run("timeout 30 tool scan \"$1\" --json --deep"), surface);
            assert!(run_check(&dir).unwrap_err().contains("`--deep`"));
            // A short flag given to the program is the program's, even when mkdir also takes -p.
            let dir = grounding_skill("shortp", GR_STEPS, &gr_run("mkdir -p /out/x\ntool scan \"$1\" --json -p"), surface);
            assert!(run_check(&dir).unwrap_err().contains("`-p`"));
            // A module's long flag after an interpreter.
            let dir = grounding_skill("pymod", GR_STEPS, &gr_run("python3 -m tool scan \"$1\" --json --deep"), surface);
            assert!(run_check(&dir).unwrap_err().contains("`--deep`"));
            // A command the Steps don't show.
            let dir = grounding_skill("objdump", GR_STEPS, &gr_run("tool scan \"$1\" --json\nx=$(objdump -x \"$1\")"), surface);
            assert!(run_check(&dir).unwrap_err().contains("`objdump`"));
            // A config key of the cartridge written through sed, not in the Steps.
            let dir = grounding_skill("savekey", GR_STEPS, &gr_run("sed -e 's|^save_dir = .*|save_dir = \"/out/m\"|' /cartridge/.sb-recipe/c.toml > /tmp/c.toml\ntool scan \"$1\" --json"), surface);
            assert!(run_check(&dir).unwrap_err().contains("`save_dir`"), "{:?}", run_check(&dir));
        }
        // The key the Steps do show (`max_depth`), in either spelling, passes.
        let dir = grounding_skill("depthkey", GR_STEPS, &gr_run("sed -e 's|^max_depth = .*|max_depth = 2|' /cartridge/.sb-recipe/c.toml > /tmp/c.toml\ntool scan \"$1\" --json"), Some(GR_SURFACE));
        assert_eq!(run_check(&dir), Ok(Some("scripts/run.sh <file>".to_string())));
        // With a saved surface, a sed fragment that is no flag or key of the cartridge is sed's text.
        let dir = grounding_skill("sedtext", GR_STEPS, &gr_run("sed -e 's|^banner = .*|banner = off|' /cartridge/.sb-recipe/c.toml > /tmp/c.toml\ntool scan \"$1\" --json"), Some(GR_SURFACE));
        assert_eq!(run_check(&dir), Ok(Some("scripts/run.sh <file>".to_string())));
        // Without one it can't be told apart from a key, so it is still asked for.
        let dir = grounding_skill("sedtext2", GR_STEPS, &gr_run("sed -e 's|^banner = .*|banner = off|' /cartridge/.sb-recipe/c.toml > /tmp/c.toml\ntool scan \"$1\" --json"), None);
        assert!(run_check(&dir).unwrap_err().contains("`banner`"));
        // A documented long flag of the cartridge passed to a utility is still asked for.
        let dir = grounding_skill("grepdeep", GR_STEPS, &gr_run("tool scan \"$1\" --json | grep --deep x || true\ntool scan \"$1\" --json"), Some(GR_SURFACE));
        assert!(run_check(&dir).unwrap_err().contains("`--deep`"));
    }

    /// Offline prediction (no box, no model): run.sh grounding with the old
    /// and new rules for every dry skill of the library copy in SB_GR_LIB;
    /// one JSON line per dry skill with a run.sh into SB_GR_OUT.
    #[test]
    #[ignore]
    fn grounding_offline_prediction() {
        let (Ok(lib), Ok(out)) = (std::env::var("SB_GR_LIB"), std::env::var("SB_GR_OUT")) else { return };
        let old_check = |dir: &Path| -> Option<String> {
            let run = std::fs::read_to_string(dir.join("scripts/run.sh")).ok()?;
            let f = parse_front(&std::fs::read_to_string(dir.join("SKILL.md")).unwrap_or_default());
            let code: String = run.lines().filter(|l| !l.trim_start().starts_with('#') && !l.trim_start().starts_with("set ")).map(strip_tests).collect::<Vec<_>>().join("\n").replace("$(", "\n").replace('`', "\n");
            let missing: Vec<String> = claims(&format!("```\n{code}\n```\n"), &[])
                .into_iter()
                .filter(|c| !BASH_WORDS.contains(&c.as_str()))
                .filter(|c| !c.starts_with("scripts/") && !c.ends_with("/run.sh"))
                .filter(|c| !f.body.contains(c.strip_prefix("/cartridge/").unwrap_or(c)))
                .collect();
            (!missing.is_empty()).then(|| format!("run.sh uses what its Steps don't show: {}", missing.iter().take(4).map(|m| format!("`{m}`")).collect::<Vec<_>>().join(", ")))
        };
        let mut rows = String::new();
        let mut names: Vec<_> = std::fs::read_dir(Path::new(&lib).join("skills")).unwrap().flatten().map(|e| e.path()).collect();
        names.sort();
        for dir in names {
            let Ok(md) = std::fs::read_to_string(dir.join("SKILL.md")) else { continue };
            let f = parse_front(&md);
            if kind_of(&f) != "dry" || !dir.join("scripts/run.sh").is_file() {
                continue;
            }
            let new = run_check(&dir).err().filter(|e| e.starts_with("run.sh uses what"));
            let old = old_check(&dir);
            rows.push_str(&serde_json::json!({
                "name": dir.file_name().unwrap().to_string_lossy(), "status": status_of(&f), "fail": meta(&f, "skillbridge-fail"),
                "old": old, "new": new, "other": run_check(&dir).err().filter(|e| !e.starts_with("run.sh uses what")),
            }).to_string());
            rows.push('\n');
        }
        std::fs::write(out, rows).unwrap();
    }

    #[test]
    fn trivial_scripts_are_rejected() {
        assert!(trivial_script("#!/bin/bash\nset -e\necho ok\nexit 0\n"));
        assert!(trivial_script("grep -q inspect docs/x.md\nls /cartridge\n"));
        assert!(trivial_script("npx rea --help || true\n"));
        assert!(!trivial_script("set -euo pipefail\nout=$(node bin/rea.mjs inspect-artifact assets/a.bin --json)\necho \"$out\" | grep -q elf\n"));
    }

    #[test]
    fn claimed_pass_without_proof_is_untested() {
        let f = parse_front("---\nname: a\ndescription: d\nmetadata:\n  skillbridge-verified: \"pass\"\n---\nbody\n");
        assert_eq!(status_of(&f), "untested");
        let g = parse_front("---\nname: a\ndescription: d\nmetadata:\n  skillbridge-verified: \"pass\"\n  skillbridge-proof: \"scripts/verify.sh exit 0\"\n---\nbody\n");
        assert_eq!(status_of(&g), "pass");
        assert!(out_of_credits("Claude Code: You're out of usage credits. Switch to another model"));
        assert!(!out_of_credits("command not found"));
    }

    #[test]
    fn library_migrates_old_layout() {
        let d = tmp("lib");
        let sk = d.join(lib_dir()).join("arch").join("render");
        std::fs::create_dir_all(&sk).unwrap();
        std::fs::write(sk.join("SKILL.md"), "---\nname: render\ndescription: Use when drawing.\n---\nVerified: pass\n").unwrap();
        std::fs::write(d.join(lib_dir()).join("arch").join("REPORT.md"), "Verdict: MINE").unwrap();
        let l = library(&d);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].slug, "arch");
        // A legacy "Verified: pass" line is a claim, not proof.
        assert_eq!(l[0].status, "untested");
        assert!(d.join(lib_dir()).join(SKILLS).join("render/SKILL.md").is_file());
        assert!(d.join(lib_dir()).join(REPORTS).join("arch.md").is_file());
        assert!(read_skill(&d, "arch", "render").unwrap().contains("Use when"));
        assert!(read_skill(&d, "arch", "../x").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn proven_compiled_veins_still_go_to_p2_last() {
        let v = |k: &str, p: &str| Vein { kind: k.into(), path: p.into(), title: String::new() };
        let veins = [v("command", "rea a"), v("command", "rea b"), v("docs", "docs/x.md"), v("command", "rea c"), v("cli", "help:rea")];
        let rest: Vec<&Vein> = veins.iter().collect();
        // rea a and rea c compiled and passed prove; rea b failed.
        let passed = vec!["rea c".to_string(), "rea a".to_string()];
        let order: Vec<&str> = p2_order(&rest, &passed).iter().map(|v| v.path.as_str()).collect();
        assert_eq!(order, vec!["rea b", "docs/x.md", "help:rea", "rea a", "rea c"], "every vein reaches P2, proven ones after all the others");
        assert_eq!(p2_order(&rest, &[]).len(), rest.len());
        // The goal lines: enrich names the compiled skill as already written;
        // a failed one keeps the compiler's transcript.
        let mut notes = std::collections::HashMap::new();
        notes.insert("rea b".to_string(), "exit 1 on app64.exe: INVALID_TARGET".to_string());
        let mut enrich = std::collections::HashMap::new();
        enrich.insert("rea a".to_string(), "rea-a".to_string());
        let la = vein_line(&veins[0], &notes, &enrich);
        assert!(la.contains("ENRICH") && la.contains("`rea-a`") && la.contains("already written") && la.contains("ADDITIONAL skill"), "{la}");
        let lb = vein_line(&veins[1], &notes, &enrich);
        assert!(lb.contains("the compiler tried it without a model: exit 1 on app64.exe") && !lb.contains("ENRICH"), "{lb}");
        assert_eq!(vein_line(&veins[2], &notes, &enrich), "- [docs] docs/x.md");
    }

    #[test]
    fn partial_tools_batch_counts_only_veins_a_new_skill_names() {
        let out = tmp("veinsdone");
        let mk = |n: &str, vein: &str| {
            std::fs::create_dir_all(out.join(n)).unwrap();
            std::fs::write(out.join(n).join("SKILL.md"), format!("---\nname: {n}\ndescription: d\nmetadata:\n  skillbridge-vein: {vein}\n---\nb")).unwrap();
        };
        mk("old-compiled", "rea a");
        let before = skill_dirs(&out);
        mk("new-one", "rea b");
        mk("new-two", "\"docs/x.md\"");
        let vs = [
            Vein { kind: "command".into(), path: "rea a".into(), title: String::new() },
            Vein { kind: "command".into(), path: "rea b".into(), title: String::new() },
            Vein { kind: "docs".into(), path: "docs/x.md".into(), title: String::new() },
            Vein { kind: "docs".into(), path: "docs/y.md".into(), title: String::new() },
        ];
        let batch: Vec<&Vein> = vs.iter().collect();
        // "rea a" only has the skill that was there before (an enrich vein): not done.
        assert_eq!(veins_done_by_skills(&out, &before, &batch), vec!["rea b".to_string(), "docs/x.md".to_string()]);
        assert!(veins_done_by_skills(&out, &skill_dirs(&out), &batch).is_empty());
    }

    #[test]
    fn modes_are_off_by_default() {
        let m = Miner::default();
        if std::env::var("SKILLBRIDGE_P2_LEAN").is_err() && std::env::var("SKILLBRIDGE_P2_TOOLS").is_err() {
            assert!(!m.lean_on() && !m.tools_on() && !m.measure_on());
            assert_eq!(m.mode_label(), None);
        }
        assert!(!ReplayOpts::default().lean && !ReplayOpts::default().tools && !ReplayOpts::default().measure);
        assert_eq!(ReplayOpts::default().wet_batches, 0);
        m.set_modes(true, false, true, 6);
        assert!(m.lean_on() && m.measure_on());
        assert_eq!(m.mode_label().as_deref(), Some("lean"));
        m.set_modes(false, true, true, 0);
        assert_eq!(m.mode_label().as_deref(), Some("tools"));
        assert!(m.tools_on(), "tools mode stays on: a failure stops the run instead of switching paths");
        m.set_modes(false, false, false, 0);
        assert_eq!(super::super::taskroute::measure_mode(), None);
    }

    // ------------------------------------------------------------ fail loud (tools mode)

    #[test]
    fn tools_session_ends_map_to_fail_loud_kinds() {
        use super::super::claude_code::SessionEnd;
        let cut = SessionEnd::cut;
        let fail = |v: SessionVerdict| match v {
            SessionVerdict::Fail(k, _) => Some(k),
            _ => None,
        };
        // Start failures.
        assert_eq!(fail(session_verdict(&cut("error_during_execution", "Claude Code didn't start: No such file or directory (os error 2)"), false, 0)), Some(ToolsFail::StartFailed));
        assert_eq!(fail(session_verdict(&cut("error_during_execution", "could not make the session folder"), false, 0)), Some(ToolsFail::StartFailed));
        assert_eq!(fail(session_verdict(&cut("tools_unavailable", "Claude Code ended without a result: error: unknown option '--permission-prompts'"), false, 0)), Some(ToolsFail::StartFailed));
        // MCP / token refused.
        assert_eq!(fail(session_verdict(&cut("tools_unavailable", "skillbridge: failed"), false, 0)), Some(ToolsFail::McpRefused));
        assert_eq!(fail(session_verdict(&cut("tools_unavailable", "the SkillBridge tool server isn't connected"), false, 3)), Some(ToolsFail::McpRefused));
        // Crashes.
        assert_eq!(fail(session_verdict(&cut("no_result", "Claude Code ended without a result: Segmentation fault"), false, 0)), Some(ToolsFail::SessionCrashed));
        assert_eq!(fail(session_verdict(&cut("success", "{}"), true, 2)), Some(ToolsFail::SessionCrashed), "a box that stopped answering is a crash");
        // Timeout: before any vein result it fails; after one it is a partial batch.
        assert_eq!(fail(session_verdict(&cut("timeout", "the batch session passed its 25 min cap"), false, 0)), Some(ToolsFail::Timeout));
        assert_eq!(session_verdict(&cut("timeout", "cap"), false, 1), SessionVerdict::Partial);
        assert_eq!(session_verdict(&cut("error_max_turns", ""), false, 0), SessionVerdict::Partial);
        // Not failures.
        assert_eq!(session_verdict(&cut("stopped", "stopped by the player"), false, 0), SessionVerdict::Stopped);
        assert_eq!(session_verdict(&SessionEnd { subtype: "success".into(), is_error: false, text: "{}".into(), ..Default::default() }, false, 0), SessionVerdict::Success);
        assert!(matches!(session_verdict(&SessionEnd { subtype: "success".into(), is_error: true, text: "Claude AI usage limit reached|1797100000".into(), ..Default::default() }, false, 0), SessionVerdict::Errored(_)), "usage walls are classified, not failed");
        assert!(matches!(session_verdict(&cut("error_during_execution", "API Error: 500"), false, 0), SessionVerdict::Errored(_)));
        // The status field is absent unless a run failed (the default JSON is unchanged).
        let j = serde_json::to_value(MinerStatus::default()).unwrap();
        assert!(j.get("last_error").is_none(), "{j}");
        assert_eq!(ToolsFail::StartFailed.as_str(), "start_failed");
        assert_eq!(ToolsFail::McpRefused.as_str(), "mcp_refused");
        assert_eq!(ToolsFail::SessionCrashed.as_str(), "session_crashed");
        assert_eq!(ToolsFail::Timeout.as_str(), "timeout");
    }

    /// A real `claude` that can't start is a start failure.
    #[tokio::test]
    async fn a_claude_that_wont_start_is_a_start_failure() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let stop = AtomicBool::new(false);
        let d = tmp("nostart");
        let end = super::super::claude_code::run_session(Path::new("/nonexistent/claude"), &[], &d.join("cwd"), "goal", 5, &stop, &tx).await;
        assert!(matches!(session_verdict(&end, false, 0), SessionVerdict::Fail(ToolsFail::StartFailed, _)), "{end:?}");
    }

    /// A real local box, the real `mine_lens`, and a stand-in for the
    /// Claude Code session (no claude, no podman, no model).
    struct Rig {
        root: PathBuf,
        sb: Arc<SandboxManager>,
        kernel: Arc<Kernel>,
        id: String,
        cart: PathBuf,
        session: super::super::Session,
        out: PathBuf,
        miner: Arc<Miner>,
        veins: Vec<Vein>,
        _lease: BoxLease,
    }

    async fn rig(tag: &str, n_veins: usize) -> Rig {
        let base = tmp(tag);
        let root = base.join("workspaces");
        let seeds = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("workspaces");
        crate::workspace::copy_dir(&seeds, &root, &["asset_graph.db"]).unwrap();
        let wm = WorkspaceManager::new(&root).unwrap();
        let sb = SandboxManager::new(&wm, Arc::new(|_| {}));
        sb.force_runtime(super::super::RuntimeKind::Local).await;
        let lease = BoxLease::new();
        let s = sb.start_job(&wm, "code-devops", BoxOwner::Miner, &lease).await.unwrap();
        for _ in 0..300 {
            match sb.list().await.into_iter().find(|x| x.id == s.id) {
                Some(c) if c.status == SessionStatus::Running && c.play.setup_status != "running" => break,
                _ => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
        let (cart, session) = sb.coop_context(&s.id).await.unwrap();
        let out = sb.out_dir(&s.id).await.unwrap().join("skills");
        std::fs::create_dir_all(&out).unwrap();
        let (sup, _rx) = crate::mcp_bus::Supervisor::new(PathBuf::from("/bin/true"), vec![]);
        let kernel = Kernel::new(crate::kernel::Router::with_defaults(), sup, Arc::new(|_| {}), Duration::ZERO);
        let miner = Arc::new(Miner::default());
        miner.set_modes(false, true, false, 0);
        let veins = (0..n_veins).map(|i| Vein { kind: "docs".into(), path: format!("docs/v{i}.md"), title: String::new() }).collect();
        Rig { root, sb, kernel, id: s.id, cart, session, out, miner, veins, _lease: lease }
    }

    impl Rig {
        async fn mine(&self) -> BatchEnd {
            let rest: Vec<&Vein> = self.veins.iter().collect();
            let mut steps = 0usize;
            self.miner.mine_lens(&self.sb, &self.kernel, &self.id, &self.cart, &self.session, &self.root, &self.out, "wet", &rest, &[], None, &mut steps).await
        }
        fn done(&self) -> Vec<String> {
            load_veins_done(&self.root, &self.session.slug, "wet")
        }
        fn vein(&self, i: usize) -> String {
            self.veins[i].path.clone()
        }
        async fn check_failed(&self, end: BatchEnd, cause: &str, batch: &str) -> MinerError {
            assert_eq!(end, BatchEnd::ToolsFailed);
            assert!(self.miner.stop.load(Ordering::SeqCst), "the run is stopped, as a user stop");
            assert_eq!(self.miner.p2_batch_calls.load(Ordering::SeqCst), 0, "no fallback: the one-step path never ran");
            let st = self.miner.status().await;
            let e = st.last_error.clone().expect("the error is in the status");
            assert_eq!((e.kind.as_str(), e.cause.as_str(), e.batch.as_str(), e.slug.as_str()), ("tools_failed", cause, batch, "code-devops"));
            assert!(!e.message.is_empty() && e.at_ms > 0);
            let j = serde_json::to_value(&st).unwrap();
            assert_eq!(j["last_error"]["kind"], "tools_failed");
            assert_eq!(j["last_error"]["cause"], cause);
            assert!(st.log.iter().any(|l| l.contains("AGENT TOOLS FAILED")), "{:?}", st.log);
            e
        }
        async fn cleanup(self) {
            let _ = self.sb.eject(&self.id, false, "test").await;
            if let Some(p) = self.root.parent() {
                let _ = std::fs::remove_dir_all(p);
            }
        }
    }

    /// A skill for `vein`, written the way a session writes it.
    fn put_skill(out: &Path, name: &str, vein: &str) {
        std::fs::create_dir_all(out.join(name).join("scripts")).unwrap();
        std::fs::write(out.join(name).join("SKILL.md"), format!("---\nname: {name}\ndescription: d\nmetadata:\n  skillbridge-vein: {vein}\n---\nbody\n")).unwrap();
        std::fs::write(out.join(name).join("scripts").join("verify.sh"), "#!/usr/bin/env bash\nset -e\nbash -n \"$0\"\n").unwrap();
    }

    /// The session's own verify_check over its token (what Claude would call).
    async fn check(token: &str, name: &str) -> String {
        let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"verify_check","arguments":{"skill":name}}}).to_string();
        match super::super::boxtool::handle(token, true, body.as_bytes()).await {
            super::super::boxtool::Reply::Json(v) => v["result"]["content"][0]["text"].as_str().unwrap_or("").to_string(),
            r => panic!("{r:?}"),
        }
    }

    fn status_in(out: &Path, name: &str) -> String {
        status_of(&parse_front(&std::fs::read_to_string(out.join(name).join("SKILL.md")).unwrap()))
    }

    type Fut = std::pin::Pin<Box<dyn Future<Output = super::super::claude_code::SessionEnd> + Send>>;

    fn hooks(ready: impl Fn() -> std::result::Result<(), String> + Send + Sync + 'static, run: impl Fn(TestSession) -> Fut + Send + Sync + 'static) -> TestHooks {
        TestHooks { ready: Box::new(ready), run: Box::new(run) }
    }

    /// Backend fix, bug 2: a REPLAY runs its mining (and coverage) as jobs
    /// inside its own. Only the outermost job sets the backend; the nested
    /// ones inherit it. Before the fix the nested MINE re-read `or_start`
    /// (None) and turned the REPLAY's OpenRouter backend off, so P2 called
    /// Claude.
    #[test]
    fn nested_jobs_keep_the_replay_backend() {
        use super::super::openrouter::OrCfg;
        let m = Miner::default();
        let or = OrCfg::from_args(Some("openrouter"), None, Some(0.5), None).unwrap().unwrap();
        // A stale MINE start (a Claude one) must not leak into the REPLAY's mining.
        *m.or_start.lock().unwrap() = None;
        let replay = Job::Replay("replykit".into(), ReplayOpts { lib: ".skill-library-replykit".into(), openrouter: Some(or.clone()), ..Default::default() });
        {
            let outer = JobDepth::enter(&m.job_depth);
            assert!(outer.outer);
            assert_eq!(m.backend_plan(&replay, outer.outer), BackendPlan::Set(Some(or.clone())));
            {
                let inner = JobDepth::enter(&m.job_depth);
                assert!(!inner.outer);
                for job in [Job::Slug("replykit".into()), Job::Coverage("replykit".into())] {
                    assert_eq!(m.backend_plan(&job, inner.outer), BackendPlan::Inherit, "a nested job keeps the REPLAY's backend");
                }
                let deeper = JobDepth::enter(&m.job_depth);
                assert!(!deeper.outer);
            }
            assert_eq!(m.job_depth.load(Ordering::SeqCst), 1);
        }
        assert_eq!(m.job_depth.load(Ordering::SeqCst), 0, "every exit path leaves the depth");
        // Top-level jobs still set their own, as before.
        let top = JobDepth::enter(&m.job_depth);
        assert!(top.outer);
        assert_eq!(m.backend_plan(&Job::Slug("replykit".into()), top.outer), BackendPlan::Set(None), "a Claude MINE");
        *m.or_start.lock().unwrap() = Some(or.clone());
        assert_eq!(m.backend_plan(&Job::Slug("replykit".into()), top.outer), BackendPlan::Set(Some(or)), "an OpenRouter MINE");
        assert_eq!(m.backend_plan(&Job::Coverage("replykit".into()), top.outer), BackendPlan::Set(None));
    }

    fn success() -> super::super::claude_code::SessionEnd {
        super::super::claude_code::SessionEnd { subtype: "success".into(), is_error: false, text: "{\"say\":\"done\",\"done\":true}".into(), ..Default::default() }
    }

    /// Batch 1 works; batch 2 can't start (Claude Code signed out). Batch 1's
    /// veins keep their results; batch 2's veins stay queued.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fail_loud_start_failure_stops_and_requeues() {
        let r = rig("fl-start", BATCH + 2).await;
        let readies = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));
        let (rd, rn) = (readies.clone(), runs.clone());
        r.miner.set_test_hooks(Some(hooks(
            move || if rd.fetch_add(1, Ordering::SeqCst) == 0 { Ok(()) } else { Err("Claude Code isn't signed in".into()) },
            move |t| {
                rn.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    for (i, v) in t.todo.iter().enumerate() {
                        put_skill(&t.out_skills, &format!("ok-{i}"), v);
                    }
                    success()
                })
            },
        )));
        let end = r.mine().await;
        let e = r.check_failed(end, "start_failed", "code-devops/wet/2").await;
        assert!(e.message.contains("isn't signed in"), "{}", e.message);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "no session for the failed batch");
        let first: Vec<String> = (0..BATCH).map(|i| r.vein(i)).collect();
        assert_eq!(r.done(), first, "batch 1 kept; batch 2 requeued");
        assert_eq!(status_in(&r.out, "ok-0"), "pass", "batch 1's skills got SkillBridge's verify as normal");
        r.cleanup().await;
    }

    /// Batch 2's tool server is refused (Claude Code reports skillbridge failed).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fail_loud_mcp_refused_stops_and_requeues() {
        let r = rig("fl-mcp", BATCH + 2).await;
        let runs = Arc::new(AtomicUsize::new(0));
        let rn = runs.clone();
        r.miner.set_test_hooks(Some(hooks(
            || Ok(()),
            move |t| {
                let k = rn.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if k == 0 {
                        for (i, v) in t.todo.iter().enumerate() {
                            put_skill(&t.out_skills, &format!("ok-{i}"), v);
                        }
                        return success();
                    }
                    // A refused token: the server answers 404, so the MCP server never connects.
                    let refused = super::super::boxtool::handle("0000-not-a-token", true, br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#).await;
                    assert_eq!(refused, super::super::boxtool::Reply::NotFound);
                    super::super::claude_code::SessionEnd::cut("tools_unavailable", "skillbridge: failed")
                })
            },
        )));
        let end = r.mine().await;
        r.check_failed(end, "mcp_refused", "code-devops/wet/2").await;
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        let first: Vec<String> = (0..BATCH).map(|i| r.vein(i)).collect();
        assert_eq!(r.done(), first);
        assert!(!r.done().contains(&r.vein(BATCH)) && !r.done().contains(&r.vein(BATCH + 1)));
        r.cleanup().await;
    }

    /// The session crashes mid-batch: the vein proved before the crash keeps
    /// its skill (SkillBridge verifies it); an unproven draft and a skill
    /// changed after its check are removed, and their veins stay queued.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fail_loud_crash_mid_batch_keeps_proved_veins_only() {
        let r = rig("fl-crash", 3).await;
        let runs = Arc::new(AtomicUsize::new(0));
        let rn = runs.clone();
        r.miner.set_test_hooks(Some(hooks(
            || Ok(()),
            move |t| {
                rn.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    put_skill(&t.out_skills, "proved", &t.todo[0]);
                    let c = check(&t.token, "proved").await;
                    assert!(c.starts_with("verify_check: pass"), "{c}");
                    put_skill(&t.out_skills, "draft", &t.todo[1]);
                    put_skill(&t.out_skills, "changed", &t.todo[2]);
                    assert!(check(&t.token, "changed").await.starts_with("verify_check: pass"));
                    std::fs::write(t.out_skills.join("changed").join("scripts").join("verify.sh"), "#!/usr/bin/env bash\nuname -m | grep -q zzz\n").unwrap();
                    super::super::claude_code::SessionEnd::cut("no_result", "Claude Code ended without a result: Segmentation fault")
                })
            },
        )));
        let end = r.mine().await;
        r.check_failed(end, "session_crashed", "code-devops/wet/1").await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(r.done(), vec![r.vein(0)], "only the proved vein is done");
        assert!(r.out.join("proved").join("SKILL.md").is_file());
        assert_eq!(status_in(&r.out, "proved"), "pass", "SkillBridge's own verify set its status");
        assert!(!r.out.join("draft").exists(), "no partial skill is left");
        assert!(!r.out.join("changed").exists(), "changed after its check: not proved");
        r.cleanup().await;
    }

    /// Session 1 hits its turn cap with one vein proved (partial); session 2
    /// times out before any vein result: fail loud, the proved vein kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fail_loud_timeout_before_any_result_stops_and_requeues() {
        let r = rig("fl-timeout", 3).await;
        let runs = Arc::new(AtomicUsize::new(0));
        let rn = runs.clone();
        r.miner.set_test_hooks(Some(hooks(
            || Ok(()),
            move |t| {
                rn.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if t.n == 1 {
                        put_skill(&t.out_skills, "first", &t.todo[0]);
                        assert!(check(&t.token, "first").await.starts_with("verify_check: pass"));
                        return super::super::claude_code::SessionEnd::cut("error_max_turns", "");
                    }
                    assert_eq!(t.todo.len(), 2, "the second session gets only the veins left");
                    super::super::claude_code::SessionEnd::cut("timeout", "the batch session passed its 25 min cap")
                })
            },
        )));
        let end = r.mine().await;
        let e = r.check_failed(end, "timeout", "code-devops/wet/1").await;
        assert!(e.message.contains("25 min cap"), "{}", e.message);
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(r.done(), vec![r.vein(0)]);
        assert_eq!(status_in(&r.out, "first"), "pass");
        r.cleanup().await;
    }

    // ------------------------------------------------------------ intent loop (REPLAY `intent_loop`)

    /// A rig whose one vein is a command intent that must exercise `--fast`.
    async fn intent_rig(tag: &str) -> Rig {
        let mut r = rig(tag, 0).await;
        r.miner.set_modes(false, false, false, 0);
        r.veins = vec![Vein { kind: "command".into(), path: "demo run".into(), title: "`demo run --help`: GAP: flags no wet skill covers yet: --fast.".into() }];
        r.miner.intent_on.store(true, Ordering::SeqCst);
        *r.miner.gap_targets.lock().unwrap() = Some(gaploop::GapTargets { wet: r.veins.clone(), dry: vec![] });
        let i = intent::Intent { path: "demo run".into(), kind: "command".into(), cmd: "demo run".into(), flags: vec!["--fast".into()], items: vec!["flag:demo run --fast".into()], attempts: 2, wish: String::new() };
        let mut plan = std::collections::BTreeMap::new();
        plan.insert(i.path.clone(), i);
        *r.miner.intents.lock().unwrap() = Some(intent::IntentRun { plan, turns: 6, ..Default::default() });
        r
    }

    /// A skill written the way a session writes it, with its own verify.sh.
    fn put_intent_skill(out: &Path, name: &str, vein: &str, body: &str, verify: &str) {
        std::fs::create_dir_all(out.join(name).join("scripts")).unwrap();
        std::fs::write(out.join(name).join("SKILL.md"), format!("---\nname: {name}\ndescription: d\nmetadata:\n  skillbridge-vein: {vein}\n---\n{body}\n")).unwrap();
        std::fs::write(out.join(name).join("scripts").join("verify.sh"), verify).unwrap();
    }

    async fn intent_mine(r: &Rig) -> BatchEnd {
        BENCH_LIB.scope(".skill-library-itest".to_string(), r.mine()).await
    }

    fn intent_rec(r: &Rig, path: &str) -> intent::IntentRec {
        r.miner.intents.lock().unwrap().as_ref().unwrap().recs.get(path).cloned().expect("the intent left a record")
    }

    fn intent_done(r: &Rig) -> Vec<String> {
        // The veins file of the shadow library the run used.
        BENCH_LIB.sync_scope(".skill-library-itest".to_string(), || load_veins_done(&r.root, &r.session.slug, "wet"))
    }

    /// intent -> fail (the program refuses a flag) -> replan with that
    /// concrete failure -> pass. Each session is the intent's own (one vein),
    /// SkillBridge's verify sets every status, and the skill is not verified twice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn intent_fail_replan_pass() {
        let r = intent_rig("it-pass").await;
        let runs = Arc::new(AtomicUsize::new(0));
        let prompts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (rn, pr) = (runs.clone(), prompts.clone());
        r.miner.set_test_hooks(Some(hooks(
            || Ok(()),
            move |t| {
                rn.fetch_add(1, Ordering::SeqCst);
                pr.lock().unwrap().push(t.prompt.clone());
                Box::pin(async move {
                    assert_eq!(t.todo, vec!["demo run".to_string()], "one intent per session");
                    if t.n == 1 {
                        put_intent_skill(&t.out_skills, "demo-fast", &t.todo[0], "Run `demo run --fast`.", "#!/usr/bin/env bash\nset -e\nbash -n \"$0\" && [ -n \"${ZZZ_NONE:-}\" ] || { echo \"error: unknown option '--fast'\"; exit 2; }\n");
                    } else {
                        put_intent_skill(&t.out_skills, "demo-fast", &t.todo[0], "Run `demo run --fast`.", "#!/usr/bin/env bash\nset -e\nbash -n \"$0\"\n");
                    }
                    success()
                })
            },
        )));
        let end = intent_mine(&r).await;
        assert_eq!(end, BatchEnd::Done);
        assert_eq!(runs.load(Ordering::SeqCst), 2, "first try + one replan");
        let p = prompts.lock().unwrap().clone();
        assert!(p[0].contains("INTENT: make a proven skill that exercises `demo run` with each of these flags: --fast") && !p[0].contains("REPLAN"), "{}", p[0]);
        assert!(p[1].contains("REPLAN (attempt 2 of 2)") && p[1].contains("flag rejected") && p[1].contains("unknown option '--fast'") && p[1].contains("keep their names): demo-fast"), "{}", p[1]);
        assert_eq!(status_in(&r.out, "demo-fast"), "pass", "SkillBridge's own verify set the status");
        let rec = intent_rec(&r, "demo run");
        assert_eq!((rec.attempts, rec.outcome.as_str()), (2, "pass"));
        assert!(!r.miner.stop.load(Ordering::SeqCst));
        assert_eq!(r.miner.p2_batch_calls.load(Ordering::SeqCst), 0);
        assert_eq!(intent_done(&r), vec!["demo run".to_string()]);
        let log = r.miner.status().await.log;
        assert!(log.iter().any(|l| l.contains("intent demo run passed on attempt 2")), "{log:?}");
        assert!(log.iter().any(|l| l.contains("wet batch 1 checked by SkillBridge: ")), "{log:?}");
        r.cleanup().await;
    }

    /// intent -> fail -> replan -> fail -> out of attempts: the gap loop counts
    /// both sessions as tries and retires the item as unrunnable with the
    /// concrete failure as its reason.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn intent_fail_fail_retire() {
        let r = intent_rig("it-retire").await;
        let runs = Arc::new(AtomicUsize::new(0));
        let prompts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (rn, pr) = (runs.clone(), prompts.clone());
        r.miner.set_test_hooks(Some(hooks(
            || Ok(()),
            move |t| {
                rn.fetch_add(1, Ordering::SeqCst);
                pr.lock().unwrap().push(t.prompt.clone());
                Box::pin(async move {
                    put_intent_skill(&t.out_skills, "demo-fast", &t.todo[0], "Run `demo run --fast`.", "#!/usr/bin/env bash\nset -e\nno-such-program-zz9 --fast\n");
                    success()
                })
            },
        )));
        let end = intent_mine(&r).await;
        assert_eq!(end, BatchEnd::Done);
        assert_eq!(runs.load(Ordering::SeqCst), 2, "never more than first try + one replan");
        let p = prompts.lock().unwrap().clone();
        assert!(p[1].contains("REPLAN (attempt 2 of 2)") && p[1].contains("command not found"), "{}", p[1]);
        assert_eq!(status_in(&r.out, "demo-fast"), "fail");
        let rec = intent_rec(&r, "demo run");
        assert_eq!((rec.attempts, rec.outcome.as_str()), (2, "fail"));
        assert!(rec.fail.starts_with("unrunnable: command not found"), "{}", rec.fail);
        assert_eq!(intent_done(&r), vec!["demo run".to_string()], "the intent concluded");
        // The gap loop's side: tries, then the retire with the reason.
        let item = super::super::coverage::Item { kind: "flag".into(), id: "demo run --fast".into(), ..Default::default() };
        let c = super::super::coverage::Coverage { items: vec![item], ..Default::default() };
        let mut st = gaploop::GapState::default();
        st.items.insert("flag:demo run --fast".into(), gaploop::GapRec { kind: "flag".into(), state: gaploop::ST_OPEN.into(), vein: "demo run".into(), ..Default::default() });
        st.pending = vec!["flag:demo run --fast".into()];
        let mut recs = std::collections::BTreeMap::new();
        recs.insert("demo run".to_string(), (rec.attempts, rec.outcome.clone(), rec.fail.clone()));
        assert_eq!(gaploop::count_tries_intents(&mut st, &c, &recs), 1);
        assert!(st.pending.is_empty());
        let none = |_: &str| false;
        gaploop::refresh_with(&mut st, &c, &std::collections::HashMap::new(), &none, 1, 2);
        let g = &st.items["flag:demo run --fast"];
        assert_eq!((g.tries, g.state.as_str()), (2, gaploop::ST_UNREACHABLE));
        assert!(g.reason.starts_with("unrunnable: command not found") && g.reason.contains("failed 2 targeted tries"), "{}", g.reason);
        r.cleanup().await;
    }

    /// Tools can't start: the intent runs on the one-step path (v1) instead
    /// of stopping the run (no fail loud in intent mode).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn intent_fails_loud_when_tools_are_unavailable() {
        let r = intent_rig("it-loud").await;
        r.miner.set_test_hooks(Some(hooks(|| Err("Claude Code isn't signed in".into()), |_t| Box::pin(async { panic!("no session may start") }))));
        let end = intent_mine(&r).await;
        assert_eq!(end, BatchEnd::ToolsFailed, "fail loud, as tools mode");
        assert_eq!(r.miner.p2_batch_calls.load(Ordering::SeqCst), 0, "no one-step fallback");
        assert!(r.miner.stop.load(Ordering::SeqCst), "the run stops");
        let e = r.miner.status().await.last_error.expect("the miner card shows the error");
        assert_eq!((e.kind.as_str(), e.cause.as_str()), ("tools_failed", "start_failed"));
        assert!(intent_done(&r).is_empty(), "the vein stays queued");
        r.cleanup().await;
    }


    /// A cartridge that declares a run config refuses to start mining when
    /// the file is missing (no box, error on the miner card); once the file
    /// is there the gate lets it through. One that declares none is not gated.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_declared_run_config_that_is_missing_stops_the_run_at_start() {
        let base = tmp("rc-gate");
        let root = base.join("workspaces");
        let seeds = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("workspaces");
        crate::workspace::copy_dir(&seeds, &root, &["asset_graph.db"]).unwrap();
        std::fs::write(root.join("code-devops").join("cartridge.toml"), "[cartridge]\nname = \"Code\"\nrun_config = \"code-box\"\n").unwrap();
        let wm = WorkspaceManager::new(&root).unwrap();
        let sb = SandboxManager::new(&wm, Arc::new(|_| {}));
        sb.force_runtime(super::super::RuntimeKind::Local).await;
        let (sup, _rx) = crate::mcp_bus::Supervisor::new(PathBuf::from("/bin/true"), vec![]);
        let kernel = Kernel::new(crate::kernel::Router::with_defaults(), sup, Arc::new(|_| {}), Duration::ZERO);
        let miner = Arc::new(Miner::default());
        let err = miner.mine_one(&sb, &wm, &kernel, &Job::Slug("code-devops".into())).await.unwrap_err().to_string();
        assert!(err.contains("RUN CONFIG MISSING") && err.contains("code-box"), "{err}");
        assert!(sb.list().await.is_empty(), "no box was started");
        let e = miner.status().await.last_error.expect("the miner card shows the error");
        assert_eq!((e.kind.as_str(), e.cause.as_str(), e.batch.as_str()), ("run_config", "missing", "code-devops/start"));
        // Every job kind is gated (here: coverage).
        assert!(miner.mine_one(&sb, &wm, &kernel, &Job::Coverage("code-devops".into())).await.is_err());
        // Unparsable is loud as well.
        std::fs::create_dir_all(super::super::runconfig::path(&root, "x").parent().unwrap()).unwrap();
        std::fs::write(super::super::runconfig::path(&root, "code-box"), "heavy_words = 3").unwrap();
        assert!(miner.run_config_gate(&root, "code-devops").await.is_err());
        assert_eq!(miner.status().await.last_error.unwrap().cause, "unparsable");
        // Present and valid: the gate passes; an undeclared cartridge is never gated.
        std::fs::write(super::super::runconfig::path(&root, "code-box"), "heavy_words = [\"x\"]\n").unwrap();
        assert!(miner.run_config_gate(&root, "code-devops").await.is_ok());
        assert!(miner.run_config_gate(&root, "content-media").await.is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The run budget: once the ledger reaches its reserve no new intent
    /// session starts, the lens ends Done (so DERIVE DRY and PROVE run) and
    /// the intents left stay queued.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn intent_budget_keeps_the_reserve_for_dry_and_prove() {
        let mut r = intent_rig("it-budget").await;
        r.veins.push(Vein { kind: "command".into(), path: "demo walk".into(), title: String::new() });
        *r.miner.gap_targets.lock().unwrap() = Some(gaploop::GapTargets { wet: r.veins.clone(), dry: vec![] });
        // 100 turns, 20% reserve (floor 20): the first intent's 75 turns leave 25 (5 above the reserve).
        *r.miner.intent_ledger.lock().unwrap() = Some(super::super::spendcap::SpendBook::new(super::super::spendcap::Allowance::of(0, 100), super::super::spendcap::Allowance::of(0, 6), 20));
        let runs = Arc::new(AtomicUsize::new(0));
        let rn = runs.clone();
        r.miner.set_test_hooks(Some(hooks(
            || Ok(()),
            move |t| {
                rn.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    put_intent_skill(&t.out_skills, "demo-fast", &t.todo[0], "Run `demo run --fast`.", "#!/usr/bin/env bash\nset -e\nbash -n \"$0\"\n");
                    super::super::claude_code::SessionEnd { subtype: "success".into(), is_error: false, text: "{}".into(), turns: 75, ..Default::default() }
                })
            },
        )));
        let end = intent_mine(&r).await;
        assert_eq!(end, BatchEnd::Done, "the lens ends Done, so dry and prove still run");
        assert_eq!(runs.load(Ordering::SeqCst), 1, "no session for the second intent");
        assert!(r.miner.intent_budget_out());
        assert_eq!(intent_done(&r), vec!["demo run".to_string()], "the second intent stays queued");
        r.cleanup().await;
    }

    #[test]
    fn intent_loop_is_off_by_default_and_the_default_output_is_byte_identical() {
        let d = ReplayOpts::default();
        assert!(!d.intent_loop);
        assert_eq!((d.intent_turns, d.intent_budget_tokens, d.intent_budget_turns, d.intent_reserve_pct), (intent::INTENT_TURNS, 0, 0, intent::RESERVE_PCT));
        // Old ReplayOpts JSON (no intent keys) loads with the loop off.
        let mut j = serde_json::to_value(&d).unwrap();
        for k in ["intent_loop", "intent_turns", "intent_budget_tokens", "intent_budget_turns", "intent_reserve_pct"] {
            j.as_object_mut().unwrap().remove(k);
        }
        let back: ReplayOpts = serde_json::from_value(j).unwrap();
        assert!(!back.intent_loop && back.intent_turns == intent::INTENT_TURNS && back.intent_reserve_pct == intent::RESERVE_PCT);
        // A gap record no intent touched serializes byte for byte as before (no `fail` key).
        let rec = gaploop::GapRec { kind: "flag".into(), need: "no-skill".into(), tries: 1, state: "open".into(), reason: String::new(), vein: "x y".into(), last_pass: 2, fail: String::new() };
        assert_eq!(serde_json::to_string(&rec).unwrap(), r#"{"kind":"flag","need":"no-skill","tries":1,"state":"open","reason":"","vein":"x y","last_pass":2}"#);
        let old: gaploop::GapRec = serde_json::from_str(r#"{"kind":"flag","need":"no-skill","tries":1,"state":"open","reason":"","vein":"x y","last_pass":2}"#).unwrap();
        assert_eq!(old, rec);
        // Retires without an intent failure keep the old reason text.
        let item = super::super::coverage::Item { kind: "flag".into(), id: "x y --z".into(), ..Default::default() };
        let c = super::super::coverage::Coverage { items: vec![item], ..Default::default() };
        let mut st = gaploop::GapState::default();
        st.items.insert("flag:x y --z".into(), gaploop::GapRec { kind: "flag".into(), state: "open".into(), tries: 2, ..Default::default() });
        let none = |_: &str| false;
        gaploop::refresh_with(&mut st, &c, &std::collections::HashMap::new(), &none, 1, 2);
        assert_eq!(st.items["flag:x y --z"].reason, "failed 2 targeted tries (still no-skill)");
        // The Miner's switches are off; outside a REPLAY nothing is in intent mode.
        let m = Miner::default();
        assert!(!m.intent_on.load(Ordering::SeqCst) && m.intents.lock().unwrap().is_none() && m.intent_ledger.lock().unwrap().is_none());
        assert!(!m.intent_mode_on());
        m.intent_on.store(true, Ordering::SeqCst);
        assert!(!m.intent_mode_on(), "never outside a shadow library run with targets");
    }

    // ------------------------------------------------------------ Skills page routes (read only)

    fn snapshot(root: &Path) -> Vec<(String, u64, Option<std::time::SystemTime>)> {
        let mut v = vec![];
        fn go(d: &Path, v: &mut Vec<(String, u64, Option<std::time::SystemTime>)>) {
            let Ok(rd) = std::fs::read_dir(d) else { return };
            for e in rd.flatten() {
                let p = e.path();
                let m = std::fs::symlink_metadata(&p).unwrap();
                v.push((p.display().to_string(), m.len(), m.modified().ok()));
                if m.is_dir() {
                    go(&p, v);
                }
            }
        }
        go(root, &mut v);
        v.sort();
        v
    }

    fn lib_skill(root: &Path, name: &str, front_extra: &str) -> PathBuf {
        let d = root.join(lib_dir()).join(SKILLS).join(name);
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(d.join("SKILL.md"), format!("---\nname: {name}\ndescription: d\nmetadata:\n  skillbridge-cartridge: rea\n{front_extra}---\nbody\n")).unwrap();
        d
    }

    #[cfg(unix)]
    #[test]
    fn skill_files_and_file_are_read_only_and_confined() {
        let root = tmp("skillfiles");
        let d = lib_skill(&root, "rea-a", "");
        std::fs::write(d.join("scripts/run.sh"), "#!/bin/sh\nrea x \"$1\"\n").unwrap();
        std::fs::create_dir_all(d.join("assets/deep")).unwrap();
        std::fs::write(d.join("assets/deep/note.txt"), "hello").unwrap();
        std::fs::write(d.join("assets/blob.bin"), [0u8, 1, 2, 3]).unwrap();
        std::fs::write(d.join("assets/big.txt"), "x".repeat(600 * 1024)).unwrap();
        let other = lib_skill(&root, "rea-b", "");
        std::fs::write(other.join("secret.txt"), "other skill").unwrap();
        std::fs::write(root.join("outside.txt"), "outside").unwrap();
        // Symlinks: one inside the folder (kept), two escaping it, one folder link (never followed).
        std::os::unix::fs::symlink(d.join("scripts/run.sh"), d.join("run-link.sh")).unwrap();
        std::os::unix::fs::symlink(root.join("outside.txt"), d.join("escape.txt")).unwrap();
        std::os::unix::fs::symlink(other.join("secret.txt"), d.join("sibling.txt")).unwrap();
        std::os::unix::fs::symlink(&other, d.join("linkdir")).unwrap();
        // A skill folder that is itself a symlink.
        std::os::unix::fs::symlink(&other, root.join(lib_dir()).join(SKILLS).join("rea-link")).unwrap();
        let before = snapshot(&root);

        let files = skill_files(&root, "rea-a").unwrap();
        let rels: Vec<&str> = files.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(rels, vec!["SKILL.md", "assets/big.txt", "assets/blob.bin", "assets/deep/note.txt", "run-link.sh", "scripts/run.sh"]);
        assert_eq!(files.iter().find(|f| f.rel == "assets/deep/note.txt").unwrap().size, 5);

        let t = skill_file(&root, "rea-a", "scripts/run.sh").unwrap();
        assert!(t.text.contains("rea x") && !t.binary && !t.truncated);
        assert_eq!(skill_file(&root, "rea-a", "run-link.sh").unwrap().text, t.text, "a link inside the folder reads");
        let big = skill_file(&root, "rea-a", "assets/big.txt").unwrap();
        assert!(big.truncated && big.text.len() as u64 == SKILL_FILE_MAX_BYTES && big.size == 600 * 1024);
        let bin = skill_file(&root, "rea-a", "assets/blob.bin").unwrap();
        assert!(bin.binary && bin.text.is_empty());

        // Traversal attempts.
        for rel in ["../rea-b/secret.txt", "../../outside.txt", "scripts/../../rea-b/secret.txt", "/etc/passwd", "./SKILL.md", "scripts\\..\\..\\outside.txt", "", "a\0b", "escape.txt", "sibling.txt", "linkdir/secret.txt"] {
            assert!(skill_file(&root, "rea-a", rel).is_err(), "{rel:?} must be refused");
        }
        for name in ["../rea-a", ".hidden", "rea-a/scripts", "", "/etc", "rea-link"] {
            assert!(skill_files(&root, name).is_err(), "name {name:?} must be refused");
            assert!(skill_file(&root, name, "SKILL.md").is_err(), "name {name:?} must be refused");
        }
        assert!(skill_file(&root, "rea-a", "scripts").is_err(), "a folder is not a file");
        assert!(skill_file(&root, "rea-a", "missing.txt").is_err());
        assert!(skill_files(&root, "no-such-skill").is_err());
        assert!(skill_rel_ok("scripts/verify.sh") && !skill_rel_ok("../x") && !skill_rel_ok("/x"));

        assert_eq!(snapshot(&root), before, "the routes write nothing");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skill_list_carries_proved_ms_and_served() {
        let root = tmp("provedms");
        let p = lib_skill(&root, "rea-proven", "  skillbridge-verified: \"pass\"\n  skillbridge-proof: \"scripts/verify.sh exit 0\"\n");
        std::fs::create_dir_all(p.join("assets")).unwrap();
        std::fs::write(p.join("assets/verify.log"), "ok\n").unwrap();
        lib_skill(&root, "rea-new", "");
        let t0 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let mut all = library(&root);
        let get = |all: &[MinedSkill], n: &str| all.iter().find(|k| k.name == n).cloned().unwrap();
        let pr = get(&all, "rea-proven");
        assert_eq!(pr.status, "pass");
        let ms = pr.proved_ms.expect("a proven skill has its prove time");
        assert!(ms <= t0 + 1000 && ms + 60_000 > t0, "{ms} vs {t0}");
        assert_eq!(get(&all, "rea-new").proved_ms, None, "never proved: null");
        let j = serde_json::to_value(get(&all, "rea-new")).unwrap();
        assert!(j["proved_ms"].is_null() && j["served"] == false);
        // Served: only while the Gateway has the cartridge on.
        super::super::gateway::mark_served(&root, &mut all);
        assert!(!get(&all, "rea-proven").served);
        super::super::gateway::set_enabled(&root, "rea", true).unwrap();
        super::super::gateway::mark_served(&root, &mut all);
        assert!(get(&all, "rea-proven").served, "a proven skill is served as a prompt");
        assert!(!get(&all, "rea-new").served, "an unproven one is not");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compiled_resume_file_round_trips() {
        let root = tmp("compiled-resume");
        let mut m = std::collections::BTreeMap::new();
        m.insert("rea a".to_string(), "rea-a".to_string());
        save_compiled(&root, "rea", &m);
        assert_eq!(load_compiled(&root, "rea"), m);
        assert!(load_compiled(&root, "other").is_empty());
        assert_eq!(compiled_file(&root, "rea").parent(), veins_file(&root, "rea", "wet").parent());
        let _ = std::fs::remove_dir_all(&root);
    }

    // ------------------------------------------------------------ proof cache (fix 4) and traced verify (fix 1)

    fn put_proof_skill(out: &Path, name: &str, verify: &str) -> PathBuf {
        let d = out.join(name);
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(d.join("SKILL.md"), format!("---\nname: {name}\ndescription: d\nmetadata:\n  skillbridge-vein: \"docs/a.md\"\n  skillbridge-kind: \"wet\"\n---\nRun it.\n")).unwrap();
        std::fs::write(d.join("scripts").join("verify.sh"), verify).unwrap();
        d
    }

    /// A skill for the discrimination tests: run.sh, verify.sh, usage and
    /// assets as given.
    fn put_discrim_skill(out: &Path, name: &str, usage: &str, run: Option<&str>, verify: &str, assets: &[(&str, &str)]) -> PathBuf {
        let d = out.join(name);
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::create_dir_all(d.join("assets")).unwrap();
        std::fs::write(d.join("SKILL.md"), format!("---\nname: {name}\ndescription: d\nmetadata:\n  skillbridge-vein: \"docs/a.md\"\n  skillbridge-kind: \"wet\"\n---\nRun `demo`.\n")).unwrap();
        if let Some(r) = run {
            std::fs::write(d.join("scripts/run.sh"), format!("#!/usr/bin/env bash\n# usage: {usage}\n{r}")).unwrap();
        }
        std::fs::write(d.join("scripts/verify.sh"), verify).unwrap();
        for (f, c) in assets {
            std::fs::write(d.join("assets").join(f), c).unwrap();
        }
        d
    }

    /// The discrimination gate (stub + fixture) and the tightened static
    /// guards, on a cartridge that declares one program (`demo`).
    #[tokio::test]
    async fn discrimination_gate_demotes_verifies_that_prove_nothing() {
        let r = rig("discrim", 0).await;
        // The cartridge declares its program (package.json bin); the real one is a fake CLI outside the box PATH.
        std::fs::write(r.cart.join("package.json"), r#"{"name":"demo","bin":{"demo":"cli.js"}}"#).unwrap();
        let fake = r.root.parent().unwrap().join("fakebin");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(fake.join("demo"), "#!/usr/bin/env bash\ncase \"$1\" in\n  scan) printf '{\"ok\":true,\"first\":\"%s\"}\\n' \"$(head -n1 \"$2\")\";;\n  version) echo 'demo 1.0';;\n  *) exit 2;;\nesac\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(fake.join("demo"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // run.sh appends the fake CLI's dir to PATH (the stubs go first).
        let path = format!("PATH=\"$PATH:{}\"\n", fake.display());
        let head = "#!/usr/bin/env bash\nset -euo pipefail\nD=$(cd \"$(dirname \"$0\")/..\" && pwd)\n";

        // 1. A fake verify: runs run.sh but checks nothing, and run.sh swallows the program's exit.
        let fake_v = put_discrim_skill(&r.out, "fake-verify", "scripts/run.sh <file>", Some(&format!("{path}demo scan \"$1\" | cat\n")), &format!("{head}bash \"$D/scripts/run.sh\" \"$D/assets/in.txt\" > /dev/null\necho OK\n"), &[("in.txt", "hello\nworld\n")]);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &fake_v, false, None).await.0, "fail", "the stub catches it");
        let md = std::fs::read_to_string(fake_v.join("SKILL.md")).unwrap();
        let f = parse_front(&md);
        assert!(meta(&f, "skillbridge-fail").unwrap().starts_with("verify does not discriminate: it still passes with `demo` replaced by a stub that prints nothing and exits 3"), "{md}");
        assert!(meta(&f, super::super::discrim::DISCRIM_KEY).unwrap().contains("DEMOTED"), "{md}");
        assert!(std::fs::read_to_string(fake_v.join("assets/discrim.log")).unwrap().contains("stub-silent: PASSED"));
        assert!(!fake_v.join("assets").join(PROOF_FILE).exists(), "a demoted skill caches no proof");

        // 2. A REA-style verify (hard-coded expectation from its fixture) still passes; the proof cache still works.
        let good = put_discrim_skill(&r.out, "real-verify", "scripts/run.sh <file>", Some(&format!("set -euo pipefail\n{path}demo scan \"$1\"\n")), &format!("{head}out=$(bash \"$D/scripts/run.sh\" \"$D/assets/in.txt\")\necho \"$out\" | grep -q '\"first\":\"hello\"'\necho OK\n"), &[("in.txt", "hello\nworld\n")]);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &good, false, None).await.0, "pass");
        let md = std::fs::read_to_string(good.join("SKILL.md")).unwrap();
        let sm = meta(&parse_front(&md), super::super::discrim::DISCRIM_KEY).unwrap().to_string();
        assert!(sm.contains("stub-silent fails") && sm.contains("stub-junk fails") && sm.contains("fixture (1 file): fails"), "{sm}");
        assert_eq!(std::fs::read_to_string(good.join("assets/in.txt")).unwrap(), "hello\nworld\n", "the fixture is restored");
        assert!(!good.join(super::super::discrim::FIXTURE_HOLD).exists());
        let skips = r.miner.proof_skips.load(Ordering::SeqCst);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &good, false, None).await.0, "pass");
        assert_eq!(r.miner.proof_skips.load(Ordering::SeqCst), skips + 1, "unchanged: the proof (with the check folded in) is reused");
        // A proof written before the check (no discrimination version in its key) doesn't count.
        let pin = r.sb.pin(&r.id).await.unwrap();
        assert!(proof_key(&good, &pin).ends_with(&pin));

        // 3. Only checks that the program said ok: the stubs fail it, the changed fixture doesn't.
        let okonly = put_discrim_skill(&r.out, "ok-only", "scripts/run.sh <file>", Some(&format!("set -euo pipefail\n{path}demo scan \"$1\"\n")), &format!("{head}bash \"$D/scripts/run.sh\" \"$D/assets/in.txt\" | grep -q '\"ok\":true'\necho OK\n"), &[("in.txt", "hello\n")]);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &okonly, false, None).await.0, "fail");
        let f = parse_front(&std::fs::read_to_string(okonly.join("SKILL.md")).unwrap());
        assert!(meta(&f, "skillbridge-fail").unwrap().starts_with("verify does not discriminate: it still passes with its input fixture changed (assets/in.txt)"), "{:?}", meta(&f, "skillbridge-fail"));
        assert_eq!(std::fs::read_to_string(okonly.join("assets/in.txt")).unwrap(), "hello\n");

        // 4. An input-free command (version) with an unrelated asset: the fixture test is skipped, no false flag.
        let free = put_discrim_skill(&r.out, "demo-version", "scripts/run.sh", Some(&format!("set -euo pipefail\n{path}demo version\n")), &format!("{head}[ \"$(bash \"$D/scripts/run.sh\")\" = 'demo 1.0' ]\necho OK\n"), &[("notes.txt", "about versions\n")]);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &free, false, None).await.0, "pass");
        let sm = meta(&parse_front(&std::fs::read_to_string(free.join("SKILL.md")).unwrap()), super::super::discrim::DISCRIM_KEY).unwrap().to_string();
        assert!(sm.contains("fixture: skipped (input-free") && sm.contains("stub-silent fails"), "{sm}");

        // 4b. Takes input, but its assets are only example outputs no script uses: no fixture test, no false flag.
        let ex = put_discrim_skill(&r.out, "examples-only", "scripts/run.sh <file>", Some(&format!("set -euo pipefail\n{path}demo scan \"$1\"\n")), &format!("{head}T=$(mktemp -d); printf 'hi\\n' > \"$T/in\"\nbash \"$D/scripts/run.sh\" \"$T/in\" | grep -q '\"first\":\"hi\"'\necho OK\n"), &[("result.json", "{\"first\":\"hi\"}\n")]);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &ex, false, None).await.0, "pass");
        let sm = meta(&parse_front(&std::fs::read_to_string(ex.join("SKILL.md")).unwrap()), super::super::discrim::DISCRIM_KEY).unwrap().to_string();
        assert!(sm.contains("fixture: skipped (no input fixture under assets/ that its scripts use)"), "{sm}");

        // 5. run.sh named only in a comment: rejected before anything runs.
        let comment = put_discrim_skill(&r.out, "comment-run", "scripts/run.sh <file>", Some(&format!("set -euo pipefail\n{path}demo scan \"$1\"\n")), "#!/usr/bin/env bash\nset -e\n# proves scripts/run.sh\nbash -n \"$0\"\n", &[("in.txt", "hello\n")]);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &comment, false, None).await.0, "fail");
        let f = parse_front(&std::fs::read_to_string(comment.join("SKILL.md")).unwrap());
        assert!(meta(&f, "skillbridge-fail").unwrap().contains("doesn't run scripts/run.sh"), "{:?}", meta(&f, "skillbridge-fail"));
        assert!(!comment.join("assets/verify.log").exists(), "nothing ran");

        // 6. A uname verify: rejected as proving nothing.
        let un = put_discrim_skill(&r.out, "uname-verify", "", None, "#!/usr/bin/env bash\nset -e\nuname -s | grep -q .\n", &[]);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &un, false, None).await.0, "fail");
        let f = parse_front(&std::fs::read_to_string(un.join("SKILL.md")).unwrap());
        assert_eq!(meta(&f, "skillbridge-fail"), Some(TRIVIAL_VERIFY_NOTE));

        // 7. An interrupted fixture run is undone by the next verify.
        let hold = good.join(super::super::discrim::FIXTURE_HOLD);
        super::super::discrim::swap_fixtures(&good, &["in.txt".to_string()]).unwrap();
        assert!(hold.exists());
        r.miner.verify_one(&r.sb, &r.id, &good, false, None).await;
        assert_eq!(std::fs::read_to_string(good.join("assets/in.txt")).unwrap(), "hello\nworld\n");
        assert!(!hold.exists());
        r.sb.eject_all().await;
    }

    /// Dev harness (ignored; never runs in CI or in the server): the
    /// discrimination dry run. Drives the real `verify_warm_one` (verify +
    /// discrimination gate) in real boxes of a SEPARATE harness root, on
    /// skills copied from a shadow library, and writes each result back to
    /// that shadow plus one JSON line per skill. Never touches the server's
    /// root, its boxes or the real library.
    /// Env: DR_ROOT (harness workspaces root: the cartridge copy, its save
    /// cache, .dos/run-config), DR_LIB (shadow library dir, name must be
    /// .skill-library-<a-z0-9->), DR_NAMES (file, one skill per line), DR_SLUG,
    /// DR_OUT (results dir), DR_BOXES (parallel boxes, default 2).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn discrim_dry_run() {
        use std::io::Write;
        let env = |k: &str| std::env::var(k).unwrap_or_default();
        let root = PathBuf::from(env("DR_ROOT"));
        let lib = PathBuf::from(env("DR_LIB"));
        let slug = env("DR_SLUG");
        let out = PathBuf::from(env("DR_OUT"));
        let boxes: usize = env("DR_BOXES").parse().unwrap_or(2);
        let lname = lib.file_name().unwrap().to_string_lossy().to_string();
        assert!(lname.starts_with(".skill-library-") && lname != ".skill-library-bench" && lname["..skill-library-".len() - 1..].chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'), "shadow only: {lname}");
        assert!(!root.join(".skill-library").exists(), "the harness root must not hold a library named like the real one");
        let names: Vec<String> = std::fs::read_to_string(env("DR_NAMES")).unwrap().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
        std::fs::create_dir_all(&out).unwrap();
        super::super::runconfig::set_root(&root);
        let wm = WorkspaceManager::new(&root).unwrap();
        let sb = SandboxManager::new(&wm, Arc::new(|_| {}));
        // Pinned: no stale-container sweep (it would remove other processes' boxes).
        sb.force_runtime(super::super::RuntimeKind::Podman).await;
        assert_eq!(sb.cache_state(&wm, &slug).unwrap(), super::super::CacheState::Ready, "shared Quick Load only (the cache is never moved)");
        let cfg = super::super::runconfig::load(&root, &slug).unwrap();
        let relays = super::super::hostsvc::start(&slug, &cfg.host_service).unwrap();
        let miner = Arc::new(Miner::default());
        if let Ok(mut m) = miner.host_mounts.lock() {
            *m = relays.iter().map(|g| g.mount()).collect();
        }
        let queue = Arc::new(std::sync::Mutex::new(names.into_iter().collect::<std::collections::VecDeque<_>>()));
        let res_file = Arc::new(std::sync::Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(out.join("results.jsonl")).unwrap()));
        let sb = Arc::new(sb);
        let t_all = std::time::Instant::now();
        let mut handles = vec![];
        for k in 0..boxes {
            let (miner, sb, wm, queue, res_file, lib, slug) = (miner.clone(), sb.clone(), WorkspaceManager::new(&root).unwrap(), queue.clone(), res_file.clone(), lib.clone(), slug.clone());
            handles.push(tokio::spawn(async move {
                let lease = BoxLease::new();
                let mut bx = miner.start_worker_box(&sb, &wm, &slug, lease, true, &format!("#dr{k}")).await.expect("box");
                assert!(sb.get(&bx.id).await.unwrap().shared_cache, "box {} must share the cache", bx.id);
                eprintln!("DR box {k}: {}", bx.id);
                loop {
                    let Some(name) = queue.lock().unwrap().pop_front() else { break };
                    let src = lib.join("skills").join(&name);
                    let dir = bx.out_skills.join(&name);
                    let _ = std::fs::remove_dir_all(&dir);
                    crate::workspace::copy_dir(&src, &dir, &[]).unwrap();
                    let vsrc = std::fs::read_to_string(dir.join("scripts/verify.sh")).unwrap_or_default();
                    let static_err = match run_check(&dir) {
                        Err(e) => Some(e),
                        Ok(_) if trivial_script(&vsrc) => Some(TRIVIAL_VERIFY_NOTE.to_string()),
                        Ok(_) => None,
                    };
                    let before = status_of(&parse_front(&std::fs::read_to_string(dir.join("SKILL.md")).unwrap_or_default()));
                    let t0 = std::time::Instant::now();
                    let st = miner.verify_warm_one(&sb, &wm, &mut bx, &name).await;
                    let ms = t0.elapsed().as_millis();
                    let dir = bx.out_skills.join(&name);
                    let f = parse_front(&std::fs::read_to_string(dir.join("SKILL.md")).unwrap_or_default());
                    let row = serde_json::json!({
                        "name": name, "before": before, "status": st, "ms": ms, "box": bx.id,
                        "fail": meta(&f, "skillbridge-fail"), "discrim": meta(&f, super::super::discrim::DISCRIM_KEY),
                        "static_err": static_err,
                    });
                    // Back to the shadow: the skill as the verify left it.
                    if dir.join("SKILL.md").is_file() {
                        let _ = std::fs::remove_dir_all(&src);
                        crate::workspace::copy_dir(&dir, &src, &[]).unwrap();
                    }
                    let _ = std::fs::remove_dir_all(&dir);
                    let mut w = res_file.lock().unwrap();
                    writeln!(w, "{row}").unwrap();
                    eprintln!("DR {name}: {st} ({ms} ms)");
                }
                let _ = sb.eject(&bx.id, false, "dry run done").await;
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        drop(relays);
        eprintln!("DR DONE in {} s", t_all.elapsed().as_secs());
        std::fs::write(out.join("done.txt"), format!("{}\n", t_all.elapsed().as_secs())).unwrap();
    }

    #[test]
    fn weak_checks_and_comment_run_sh_are_rejected_statically() {
        assert!(trivial_script("#!/usr/bin/env bash\nset -e\nuname -s | grep -q .\n"));
        assert!(trivial_script("true\ntest -n \"$HOME\"\nhostname | grep -q .\n"));
        assert!(trivial_script("env | grep -q PATH\ncommand -v rea\nbash -c 'uname -a'\n"));
        assert!(trivial_script("x=$(date)\n[ -n \"$x\" ] && echo ok\n"));
        assert!(!trivial_script("bash \"$D/scripts/run.sh\" a > /dev/null\n"));
        assert!(!trivial_script("timeout 30 rea inspect-artifact x --json | grep -q elf\n"));
        assert!(!trivial_script("env FOO=1 node -e 'process.exit(0)'\n"));
        let d = std::env::temp_dir().join(format!("discrim-static-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(d.join("SKILL.md"), "---\nname: x\ndescription: d\nmetadata:\n  skillbridge-kind: \"wet\"\n---\nbody\n").unwrap();
        std::fs::write(d.join("scripts/run.sh"), "#!/usr/bin/env bash\n# usage: scripts/run.sh <f>\nnode x.js \"$1\"\n").unwrap();
        std::fs::write(d.join("scripts/verify.sh"), "#!/usr/bin/env bash\n# runs scripts/run.sh\nnode -e 1\n").unwrap();
        assert!(run_check(&d).unwrap_err().contains("doesn't run scripts/run.sh"));
        std::fs::write(d.join("scripts/verify.sh"), "#!/usr/bin/env bash\necho 'bash scripts/run.sh'\nnode -e 1\n").unwrap();
        assert!(run_check(&d).unwrap_err().contains("doesn't run scripts/run.sh"));
        std::fs::write(d.join("scripts/verify.sh"), "#!/usr/bin/env bash\nD=$(dirname \"$0\")\nbash \"$D/run.sh\" a | grep -q x\n").unwrap();
        assert!(run_check(&d).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A proven skill whose files and cartridge pin are unchanged since its
    /// last passing verify is not run again; the first verify always runs;
    /// a changed script, a different pin, or a failure means a full run.
    #[tokio::test]
    async fn an_unchanged_proven_skill_is_not_verified_again() {
        let r = rig("proof-cache", 0).await;
        let count = r.root.parent().unwrap().join("verify-runs");
        let v = format!("#!/usr/bin/env bash\nset -euo pipefail\necho run >> '{}'\nbash -n \"$0\"\n", count.display());
        let d = put_proof_skill(&r.out, "pc-skill", &v);
        let runs = || std::fs::read_to_string(&count).map(|s| s.lines().count()).unwrap_or(0);
        // First-ever verify: always runs (no proof recorded yet).
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &d, false, None).await.0, "pass");
        assert_eq!(runs(), 1);
        let proof = std::fs::read_to_string(d.join("assets").join(PROOF_FILE)).unwrap();
        assert!(proof.contains('@') && proof.ends_with(&r.sb.pin(&r.id).await.unwrap()), "{proof}");
        let md = std::fs::read_to_string(d.join("SKILL.md")).unwrap();
        let log = std::fs::read(d.join("assets/verify.log")).unwrap();
        // Unchanged: not run again; status, proof and log stand as they were.
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &d, false, None).await.0, "pass");
        assert_eq!(runs(), 1, "no second run");
        assert_eq!(r.miner.proof_skips.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read_to_string(d.join("SKILL.md")).unwrap(), md);
        assert_eq!(std::fs::read(d.join("assets/verify.log")).unwrap(), log);
        // A changed script: the full verify runs.
        std::fs::write(d.join("scripts/verify.sh"), format!("{v}# changed\n")).unwrap();
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &d, false, None).await.0, "pass");
        assert_eq!(runs(), 2);
        // A new file under scripts/ is a change too.
        std::fs::write(d.join("scripts/helper.sh"), "true\n").unwrap();
        r.miner.verify_one(&r.sb, &r.id, &d, false, None).await;
        assert_eq!(runs(), 3);
        // A different cartridge pin: the full verify runs.
        let p = std::fs::read_to_string(d.join("assets").join(PROOF_FILE)).unwrap();
        std::fs::write(d.join("assets").join(PROOF_FILE), format!("{}@other-pin", p.split('@').next().unwrap())).unwrap();
        r.miner.verify_one(&r.sb, &r.id, &d, false, None).await;
        assert_eq!(runs(), 4);
        // Only a pass records a proof: a failing verify removes it, and the
        // next verify runs.
        std::fs::write(d.join("scripts/verify.sh"), format!("#!/usr/bin/env bash\necho run >> '{}'\nbash -n \"$0\"\nexit 3\n", count.display())).unwrap();
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &d, false, None).await.0, "fail");
        assert!(!d.join("assets").join(PROOF_FILE).exists());
        r.miner.verify_one(&r.sb, &r.id, &d, false, None).await;
        assert_eq!(runs(), 6);
        // A skill not proven (no status pass) is always verified.
        assert_eq!(r.miner.proof_skips.load(Ordering::SeqCst), 1);
        assert_eq!(proof_key(&d, "a"), proof_key(&d, "a"));
        assert_ne!(proof_key(&d, "a"), proof_key(&d, "b"));
        r.sb.eject_all().await;
    }

    fn put_needs_skill(out: &Path, name: &str, needs: &str, verify: Option<&str>) -> PathBuf {
        let d = out.join(name);
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(d.join("SKILL.md"), format!("---\nname: {name}\ndescription: d\nmetadata:\n  skillbridge-vein: \"docs/a.md\"\n  skillbridge-kind: \"wet\"\n  skillbridge-needs: \"{needs}\"\n---\nRun it.\n")).unwrap();
        if let Some(v) = verify {
            std::fs::write(d.join("scripts").join("verify.sh"), v).unwrap();
        }
        d
    }

    /// NEEDS VERIFY in SkillBridge's own verify (real local box): a claim with
    /// nothing to run stays needs with the decision recorded; a claimed skill
    /// whose real run fails for lack of the gear it claims is needs with the
    /// evidence; any other failure is a fail; an unclaimed CUDA failure is a fail.
    #[tokio::test]
    async fn needs_claims_are_checked_and_only_gear_failures_become_needs() {
        let r = rig("needs-verify", 0).await;
        let front = |d: &Path| parse_front(&std::fs::read_to_string(d.join("SKILL.md")).unwrap());
        let check = |d: &Path| meta(&front(d), super::super::needsverify::CHECK_KEY).unwrap_or("").to_string();
        // Nothing to run: needs either way, the decision recorded and logged.
        let a = put_needs_skill(&r.out, "nv-soft-gpu", "a GPU (two full models are loaded)", None);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &a, false, None).await.0, "needs");
        assert!(check(&a).starts_with("prove: "), "{}", check(&a));
        let b = put_needs_skill(&r.out, "nv-device", "an Android device over adb", None);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &b, false, None).await.0, "needs");
        assert!(check(&b).starts_with("keep: ") && check(&b).contains("android"), "{}", check(&b));
        let log = r.miner.status().await.log.clone();
        assert!(log.iter().any(|l| l.contains("nv-soft-gpu: needs claim \"a GPU (two full models are loaded)\": box has") && l.contains("→ proving")), "{log:?}");
        assert!(log.iter().any(|l| l.contains("nv-device: needs claim") && l.contains("→ kept needs")), "{log:?}");
        // A real run that fails for lack of the claimed GPU: needs, with evidence.
        let cuda = "#!/usr/bin/env bash\npython3 -c 'import sys; sys.stderr.write(\"AssertionError: Torch not compiled with CUDA enabled\\n\"); sys.exit(1)'\n";
        let c = put_needs_skill(&r.out, "nv-cuda", "a GPU", Some(cuda));
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &c, false, None).await.0, "needs");
        assert!(check(&c).contains("failed for lack of gpu") && check(&c).contains("CUDA"), "{}", check(&c));
        assert!(meta(&front(&c), "skillbridge-fail").is_none());
        // Claimed, but the run fails for another reason: an ordinary fail (the fix step's job).
        let d = put_needs_skill(&r.out, "nv-other", "a GPU", Some("#!/usr/bin/env bash\npython3 -c 'import sys; print(\"expected 3 refusals, got 2\"); sys.exit(1)'\n"));
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &d, false, None).await.0, "fail");
        assert!(check(&d).starts_with("ran: "), "{}", check(&d));
        // A CUDA failure of a class the claim doesn't name: a fail.
        let e = put_needs_skill(&r.out, "nv-netonly", "network to download the model", Some(cuda));
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &e, false, None).await.0, "fail");
        // No claim at all: a CUDA failure is a fail, and no check line is written.
        let f = put_proof_skill(&r.out, "nv-unclaimed", cuda);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &f, false, None).await.0, "fail");
        assert_eq!(check(&f), "");
        // Claimed and the run passes: pass.
        let g = put_needs_skill(&r.out, "nv-pass", "a GPU recommended", Some("#!/usr/bin/env bash\npython3 -c 'assert 6 * 7 == 42'\n"));
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &g, false, None).await.0, "pass");
        assert!(check(&g).starts_with("proved: "), "{}", check(&g));
        r.sb.eject_all().await;
    }

    /// PTY in SkillBridge's own verify (real local box): a verify that stops
    /// for lack of a terminal is retried once on a pty and that run decides;
    /// a skill that declares a terminal gets its keystrokes typed; any other
    /// failure is not retried.
    #[tokio::test]
    async fn a_verify_that_needs_a_terminal_runs_on_a_pty() {
        let have = |b: &str| std::process::Command::new("sh").arg("-c").arg(format!("command -v {b}")).output().is_ok_and(|o| o.status.success());
        if !have("python3") || !(have("script") || have("python3")) {
            eprintln!("SKIP: no python3");
            return;
        }
        let r = rig("pty-verify", 0).await;
        let tty_or_warn = "#!/usr/bin/env bash\npython3 -c 'import sys\nif not sys.stdin.isatty():\n    sys.stderr.write(\"Warning: Input is not a terminal (fd=0).\\n\"); sys.exit(3)\nprint(\"on a tty\")' | grep -q 'on a tty'\n";
        let a = put_proof_skill(&r.out, "pty-auto", tty_or_warn);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &a, false, None).await.0, "pass");
        let log = r.miner.status().await.log.clone();
        assert!(log.iter().any(|l| l.contains("pty-auto: its verify stopped for lack of a terminal; running it once more under a pseudo-terminal")), "{log:?}");
        // Declared, with keys: the answer is typed into the terminal.
        let ask = "#!/usr/bin/env bash\npython3 -c 'import sys\nif not sys.stdin.isatty():\n    print(\"no answer\"); sys.exit(5)\nsys.exit(0 if input() == \"yes\" else 6)'\n";
        let b = put_proof_skill(&r.out, "pty-keys", ask);
        std::fs::create_dir_all(b.join("assets")).unwrap();
        std::fs::write(b.join("assets").join(super::super::pty::KEYS_FILE), "yes\\r\n").unwrap();
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &b, false, None).await.0, "pass", "{}", std::fs::read_to_string(b.join("assets/verify.log")).unwrap_or_default());
        // The same script without the keys file: a plain run, which fails and is not retried.
        let c = put_proof_skill(&r.out, "pty-none", ask);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &c, false, None).await.0, "fail");
        let log = r.miner.status().await.log.clone();
        assert!(!log.iter().any(|l| l.contains("pty-none: its verify stopped")), "{log:?}");
        r.sb.eject_all().await;
    }

    /// The traced verify (intent loop) is the same run: same status and
    /// verify.log as untraced, the side files never stay, and the trace
    /// names the failing step.
    #[tokio::test]
    async fn a_traced_verify_names_the_failing_step_and_changes_nothing_else() {
        let r = rig("traced-verify", 0).await;
        let v = "#!/usr/bin/env bash\nset -euo pipefail\nD=$(cd \"$(dirname \"$0\")/..\" && pwd)\ntrap 'true cleanup' EXIT\necho '{\"x_progress\":{\"completed\":0,\"total\":1}}' >&2\necho 'step one fine'\nls \"$D/no-such-input\" > /dev/null\necho OK\n";
        let a = put_proof_skill(&r.out, "tv-plain", v);
        let b = put_proof_skill(&r.out, "tv-traced", v);
        assert_eq!(r.miner.verify_one(&r.sb, &r.id, &a, false, None).await.0, "fail");
        let mut trace = String::new();
        assert_eq!(r.miner.verify_one_traced(&r.sb, &r.id, &b, &mut trace).await.0, "fail");
        let la = std::fs::read_to_string(a.join("assets/verify.log")).unwrap();
        let lb = std::fs::read_to_string(b.join("assets/verify.log")).unwrap();
        assert_eq!(la.replace("tv-plain", "X"), lb.replace("tv-traced", "X"), "verify.log is the same as untraced");
        assert!(!lb.contains("+ "), "the trace never reaches verify.log: {lb}");
        assert!(!b.join("assets").join(TRACE_FILE).exists() && !b.join("assets").join(TRACE_ENV_FILE).exists(), "side files removed");
        let step = intent::failing_step(&trace, v, "verify.sh");
        assert_eq!(step.as_deref(), Some("line 7: ls \"$D/no-such-input\" > /dev/null"), "trace:\n{trace}");
        let e = intent::error_lines(&lb, intent::ERROR_CHARS);
        assert!(e.contains("No such file") && !e.contains("progress"), "{e}");
        r.sb.eject_all().await;
    }

    #[test]
    fn the_traced_verify_command_only_adds_the_trace() {
        for iso in [false, true] {
            let t = verify_command_traced("s1", iso, VERIFY_SECS);
            let p = verify_command("s1", iso, VERIFY_SECS);
            assert!(t.contains("BASH_XTRACEFD=9 timeout 100 bash -x \"${OUT_DIR:-/out}/skills/s1/scripts/verify.sh\" 2>&1"), "{t}");
            assert!(t.contains("assets/.dos-verify-trace.env"));
            assert_eq!(t.replace(&t[t.find("{ exec 9>").unwrap()..t.find(" 2>&1").unwrap()], "X"), p.replace(&p[p.find("timeout 100 bash").unwrap()..p.find(" 2>&1").unwrap()], "X"));
        }
        assert!(TRACE_ENV.contains("unset BASH_ENV") && TRACE_ENV.contains("export -n BASH_XTRACEFD"), "nothing reaches the scripts verify.sh runs");
    }

}
