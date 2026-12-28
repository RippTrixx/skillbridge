//! REPLAY and the MASTERY stages: the manual mastery passes, automated.
//!
//! A REPLAY job runs inside a shadow library (`.skill-library-<name>`, see
//! `BENCH_LIB`): every library read and write of the job goes there, never
//! to the real `.skill-library`. It
//! 1. (optionally) mines the cartridge from zero with the normal pipeline
//!    (prospect, wet, dry, prove, assay, finish), into the shadow;
//! 2. runs mastery passes until a pass gains less than `min_gain` points of
//!    the proven coverage score (or `passes` is reached):
//!    - GAP SCAN: score the shadow against the cartridge's surface and save
//!      the gaps (`reports/<slug>.gaps-<n>.md`);
//!    - GEAR CHECK: skills marked `needs` whose need is gear the box's
//!      Quick Load cache already carries (Ghidra, JDK, the shared gear) go
//!      back to P2 with how to use that gear;
//!    - FLAG COVERAGE: for each command with unproven flags, one proven wet
//!      and one proven dry skill that run it get `scripts/flags.sh`, which
//!      replays the skill's own recorded call with the program's global
//!      output flags (and its default enums and smallest budgets) and
//!      checks every output; its verify runs it;
//!    - FIX: a flag-staged skill that fails steps down a ladder (fewer flag
//!      groups) and is re-tested again; the last step restores the skill as
//!      it was. Failed skills go back to P2 with their failure;
//!    - RE-PROVE: every change is re-tested through the worker queue
//!      (`run_batch`), and untested skills are proven; only those runs set
//!      a status.
//!
//! The pass table goes to `reports/<slug>.replay.md` / `.replay.json` in
//! the shadow.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::gaploop::{self, GapPassRow, GapState, SkInfo};
use super::sweep::{self, SweepRec, SweepState};
use super::{copy_tree, lib_dir, library, parse_front, real_lib, status_of, valid_bench_name, BatchKind, Job, Miner, REPORTS, SKILLS};
#[cfg(test)]
use super::LIBRARY_DIR;
use crate::error::Error;
use crate::kernel::Kernel;
use crate::sandbox::coverage::{self as cov, Coverage};
use crate::sandbox::{BoxLease, SandboxManager};
use crate::workspace::WorkspaceManager;
use crate::Result;

/// The call recorder + replay frame of flags.sh (generic); the flag
/// family's own checks come from the run config's flag profile.
const TPL: &str = include_str!("mastery_flags.tpl.sh");
use super::super::runconfig::{FlagPart, FlagProfile, RunConfig};

/// Where a skill's files are kept before the flag stage first changes it.
pub(super) const BEFORE_DIR: &str = "mastery-before";
/// A verify that took longer than this starts at the S-only rung (each
/// replay adds a run of the command; verify.sh still has 100 s).
const SLOW_VERIFY_MS: u64 = 30_000;
/// Most skills one pass hands to P2 (gear, fix).
const P2_PER_PASS: usize = 40;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayOpts {
    /// Shadow library folder name (`.skill-library-<name>`).
    pub lib: String,
    /// Start from an empty shadow (an existing one is kept aside, renamed).
    pub from_zero: bool,
    /// Run the mining pipeline first (else only the mastery passes).
    pub mine: bool,
    pub passes: usize,
    /// Stop when a pass gains less than this many points (proven score).
    pub min_gain: f64,
    pub workers: Option<usize>,
    /// Let the gear and fix stages and PROVE use P2 (the model).
    pub p2: bool,
    /// Score against the real library's saved surface (same denominator as
    /// the baseline); the mining run's own scan is kept beside it.
    pub real_surface: bool,
    /// Most P2 steps one mining run gives the wet lens (0: no cap).
    pub wet_steps: usize,
    /// Miner v2: compiler first, per-task routing, park at the usage wall.
    pub v2: bool,
    /// v2: compile CLI command veins only, no model at all.
    pub compile_only: bool,
    /// v2: wait out Claude's usage wall inside the job, then carry on.
    pub wait_reset: bool,
    /// Lean prompt for P2 steps (SKILLBRIDGE_P2_LEAN for this run only).
    pub lean: bool,
    /// Agent tools: one Claude Code session per wet batch (SKILLBRIDGE_P2_TOOLS for this run only).
    pub tools: bool,
    /// A/B measurement without changing the prompt (on by itself with lean or tools).
    pub measure: bool,
    /// Most wet batches one mining run does (0: no cap), so both A/B arms mine the same first veins.
    pub wet_batches: usize,
    /// Gap loop (spec v3): each pass turns the open coverage gaps into
    /// targeted veins (no model) and mines them through the v1 wet -> dry ->
    /// prove pipeline, retires what can't be proven, and stops at open = 0.
    /// Off: the passes are exactly as before.
    #[serde(default)]
    pub gap_loop: bool,
    /// Gap loop: most gap veins (wet + dry) mined per pass.
    #[serde(default = "default_gap_veins")]
    pub gap_veins_per_pass: usize,
    /// A from-zero shadow starts as a read-only copy of the real library's
    /// skills (the real one is only read).
    #[serde(default)]
    pub seed_from_real: bool,
    /// Probe stage (spec v4): before the passes, probes find the surface the
    /// help scan misses (routes, entry points and their arguments, scripts,
    /// config/env, MCP tools, UI routes) with evidence and no model; strong
    /// items join the score. Off: the surface and every report as before.
    #[serde(default)]
    pub probe: bool,
    /// Probe stage: re-probe every this many passes (0: never).
    #[serde(default = "default_probe_every")]
    pub probe_every: usize,
    /// Per run: words dropped from the unreachable list for this run only
    /// (a cartridge whose own program is, say, a Go binary).
    #[serde(default)]
    pub unreachable_ignore: Vec<String>,
    /// Scripts byproduct (spec v4 §4, Phase A): a passing verify freezes the
    /// run.sh it executed as `scripts/<skill>.sh` (this run only).
    #[serde(default)]
    pub proven_scripts: bool,
    /// TEMPORARY (to be removed once mining is tuned): the
    /// shared-flag sweep. Each pass, before anything spends the model, flags
    /// most of a program's commands take are replayed on skills that already
    /// pass (no model); SkillBridge's verify run proves them or not.
    #[serde(default)]
    pub shared_flag_sweep: bool,
    /// Sweep: share of a program's commands a flag must appear in (0.5).
    #[serde(default = "default_share")]
    pub shared_flag_share: f64,
    /// Gap loop: most gap veins per mining run (0: the whole pass in one run,
    /// as before). Smaller runs reach their dry and prove stages before the
    /// Claude usage limit can cut them off.
    #[serde(default)]
    pub gap_chunk: usize,
    /// Gap loop: targeted tries before an item retires (2, the spec's N).
    #[serde(default = "default_max_tries")]
    pub gap_max_tries: u32,
    /// Gap loop: the "skills already mined" list in a targeted batch's goal
    /// names only the library skills for that batch's veins (not every skill
    /// of the cartridge); a new skill that takes a library skill's name is
    /// renamed instead of replacing it.
    #[serde(default)]
    pub gap_lean_prompt: bool,
    /// A P2 reply that isn't one JSON object (nothing ran, nothing written)
    /// gets one note to answer again, instead of ending the batch (REPLAY only).
    #[serde(default)]
    pub bad_reply_nudge: bool,
    /// Gap loop: veins per wet batch in a targeted run (0: the normal 6).
    #[serde(default)]
    pub gap_batch: usize,
    /// Gap loop, once on resume: items of the last gap pass whose wet vein
    /// had run (the shadow's wet veins-done list) but got no try because that
    /// pass ended on the usage limit before this fix get the try now
    /// (only items still with no wet skill, by the partial-run rule).
    #[serde(default)]
    pub gap_backfill: bool,
    /// Gap loop: each targeted wet vein is an INTENT with its own short
    /// agent-tools session (box_exec + verify_check), judged by SkillBridge's
    /// verify and replanned once with the concrete failure; v1 per intent when
    /// tools can't run. Off: targeted runs are exactly as before.
    #[serde(default)]
    pub intent_loop: bool,
    /// Intent loop: most tool calls (turns) per intent session.
    #[serde(default = "default_intent_turns")]
    pub intent_turns: usize,
    /// Intent loop: run budget in weighted tokens (cache reads at 10%); 0: no cap.
    #[serde(default)]
    pub intent_budget_tokens: u64,
    /// Intent loop: run budget in model turns; 0: no cap.
    #[serde(default)]
    pub intent_budget_turns: u64,
    /// Intent loop: share of the run budget kept for DERIVE DRY and PROVE.
    #[serde(default = "default_reserve_pct")]
    pub intent_reserve_pct: u64,
    /// Model backend for this run: None is Claude (the default, unchanged);
    /// Some runs the Strong tier on OpenRouter (run config `backend`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openrouter: Option<crate::sandbox::openrouter::OrCfg>,
}

fn default_intent_turns() -> usize {
    super::intent::INTENT_TURNS
}

fn default_reserve_pct() -> u64 {
    super::intent::RESERVE_PCT
}

fn default_share() -> f64 {
    super::sweep::DEFAULT_SHARE
}

fn default_max_tries() -> u32 {
    gaploop::MAX_TRIES
}

fn default_probe_every() -> usize {
    crate::sandbox::probe::DEFAULT_PROBE_EVERY
}

fn default_gap_veins() -> usize {
    gaploop::DEFAULT_VEINS_PER_PASS
}

impl Default for ReplayOpts {
    fn default() -> Self {
        ReplayOpts { lib: ".skill-library-bench".into(), from_zero: true, mine: true, passes: 6, min_gain: 1.0, workers: None, p2: true, real_surface: true, wet_steps: 120, v2: false, compile_only: false, wait_reset: true, lean: false, tools: false, measure: false, wet_batches: 0, gap_loop: false, gap_veins_per_pass: gaploop::DEFAULT_VEINS_PER_PASS, seed_from_real: false, probe: false, probe_every: crate::sandbox::probe::DEFAULT_PROBE_EVERY, unreachable_ignore: vec![], proven_scripts: false, shared_flag_sweep: false, shared_flag_share: super::sweep::DEFAULT_SHARE, gap_chunk: 0, gap_max_tries: gaploop::MAX_TRIES, gap_lean_prompt: false, bad_reply_nudge: false, gap_batch: 0, gap_backfill: false, intent_loop: false, intent_turns: super::intent::INTENT_TURNS, intent_budget_tokens: 0, intent_budget_turns: 0, intent_reserve_pct: super::intent::RESERVE_PCT, openrouter: None }
    }
}

/// Per-skill mastery state, saved in the shadow between passes.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MasteryState {
    /// Flag rung per skill: 0 full ... 3 S only, 4 given up (restored).
    pub level: BTreeMap<String, u8>,
    /// The command each flag-staged skill replays.
    pub cmd: BTreeMap<String, String>,
    /// Skills already handed to P2 by the gear / fix stages.
    pub gear_tried: Vec<String>,
    pub fix_tried: Vec<String>,
    pub passes: Vec<PassRow>,
    /// Mining runs so far, and how many new skills the last one added.
    #[serde(default)]
    pub mine_runs: usize,
    #[serde(default)]
    pub last_mine_new: Option<usize>,
    /// Gap loop: the gap list, try counts and retire states (absent when unused).
    #[serde(default, skip_serializing_if = "GapState::is_empty")]
    pub gap: GapState,
    /// TEMPORARY shared-flag sweep: what it staged (absent when unused).
    #[serde(default, skip_serializing_if = "SweepState::is_empty")]
    pub sweep: SweepState,
    /// Flag stage: skills it gave up on, with the proof they were restored
    /// to (`assets/verify.proof`). Not staged again while that proof stands
    /// (same files, same cartridge pin); any change lets it try again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub flag_gave_up: BTreeMap<String, String>,
    /// Needs verify: skills already sent back to be proved despite their
    /// `skillbridge-needs` claim (once each).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs_tried: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PassRow {
    pub pass: usize,
    pub label: String,
    pub score: f64,
    pub proven_score: f64,
    pub flag_total: usize,
    pub flag_both: usize,
    pub flag_proven: usize,
    pub cmd_total: usize,
    pub cmd_both: usize,
    pub cmd_proven: usize,
    pub lib: BTreeMap<String, usize>,
    pub flag_staged: usize,
    pub flag_kept: usize,
    pub gear: usize,
    pub fixed: usize,
    pub at_ms: u64,
}

fn state_path(shadow: &Path, slug: &str) -> PathBuf {
    shadow.join(REPORTS).join(format!("{slug}.mastery.json"))
}

fn load_state(shadow: &Path, slug: &str) -> MasteryState {
    std::fs::read_to_string(state_path(shadow, slug)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_state(shadow: &Path, slug: &str, st: &MasteryState) {
    let _ = std::fs::create_dir_all(shadow.join(REPORTS));
    let _ = std::fs::write(state_path(shadow, slug), serde_json::to_string_pretty(st).unwrap_or_default());
}

// ------------------------------------------------------------------ seeding from the real library

/// Copy a folder's regular files and folders; symlinks are skipped, so the
/// copy never points back into the source.
fn copy_plain(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)?.flatten() {
        let ft = e.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            copy_plain(&e.path(), &to.join(e.file_name()))?;
        } else if ft.is_file() {
            std::fs::copy(e.path(), to.join(e.file_name()))?;
        }
    }
    Ok(())
}

/// `seed_from_real`: copy the real library's skills into a fresh shadow.
/// The real library is only read (read_dir and copy's read side); the
/// shadow must be a valid shadow name, distinct from and not inside the
/// real one. Returns the number of skills copied.
pub fn seed_from_real(real: &Path, shadow: &Path) -> std::io::Result<usize> {
    let bad = |m: &str| std::io::Error::other(m.to_string());
    let name = shadow.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if !valid_bench_name(&name) {
        return Err(bad("seed: the target is not a shadow library"));
    }
    // Checked before anything is created, so a refused target writes nothing.
    let rc = real.canonicalize()?;
    let sc = shadow.parent().ok_or_else(|| bad("seed: no parent"))?.canonicalize()?.join(&name);
    if rc == sc || sc.starts_with(&rc) || rc.starts_with(&sc) {
        return Err(bad("seed: the shadow can't be the real library or overlap it"));
    }
    std::fs::create_dir_all(shadow.join(SKILLS))?;
    let to = shadow.join(SKILLS);
    let mut n = 0;
    for e in std::fs::read_dir(real.join(SKILLS))?.flatten() {
        let ft = e.file_type()?;
        let dest = to.join(e.file_name());
        if !ft.is_dir() || ft.is_symlink() || !e.path().join("SKILL.md").is_file() || dest.exists() {
            continue;
        }
        copy_plain(&e.path(), &dest)?;
        n += 1;
    }
    Ok(n)
}

/// Status, need and vein of every library skill of a cartridge.
fn skill_info(root: &Path, slug: &str) -> HashMap<String, SkInfo> {
    library(root).into_iter().filter(|k| k.slug == slug).map(|k| (k.name, SkInfo { status: k.status, note: k.note, vein: k.vein })).collect()
}

// ------------------------------------------------------------------ hiding the real library's copies

/// Move the box's `.dos/skills` and `.dos/fixes` (copies the Quick Load
/// cache carries) out of the box's view. Returns (from, to) pairs.
pub fn hide_dos(cart: &Path, id: &str) -> Vec<(PathBuf, PathBuf)> {
    let mut v = vec![];
    let Some(parent) = cart.parent() else { return v };
    for sub in ["skills", "fixes"] {
        let from = cart.join(".dos").join(sub);
        if !from.exists() {
            continue;
        }
        let to = parent.join(format!(".bench-hidden-{id}-{sub}"));
        let _ = std::fs::remove_dir_all(&to);
        if std::fs::rename(&from, &to).is_ok() {
            v.push((from, to));
        }
    }
    v
}

pub fn unhide_dos(v: &[(PathBuf, PathBuf)]) {
    for (from, to) in v {
        let _ = std::fs::remove_dir_all(from);
        let _ = std::fs::rename(to, from);
    }
}

// ------------------------------------------------------------------ flag stage (pure parts)

/// What the flag stage remembers about a skill it gave up on: the proof
/// its last passing verify recorded (files + cartridge pin), or, for a
/// skill proven before proofs were recorded, the hash of its files.
pub(super) fn flag_memo(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("assets").join(super::PROOF_FILE)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| format!("files:{}", super::skill_proof_hash(dir)))
}

/// Flag groups a command's own help offers (the run config's flag profile;
/// in its order).
pub fn parts_for(help: &str, prof: &FlagProfile) -> Vec<String> {
    let has = |fs: &[String]| !fs.is_empty() && fs.iter().all(|f| cov::has_token(help, f));
    let mut p: Vec<String> = vec![];
    for part in &prof.parts {
        if part.after.as_ref().is_some_and(|a| !p.contains(a)) {
            continue;
        }
        if has(&part.requires) {
            p.push(part.id.clone());
        }
    }
    p
}

/// (flag, kind, value): budgets at their smallest value, enums at the value
/// the help names as the default ("Omit for X", "default: X").
pub fn specs_for(help: &str, prof: &FlagProfile) -> Vec<(String, String, String)> {
    let mut v: Vec<(String, String, String)> = vec![];
    for l in help.lines() {
        let t = l.trim_start();
        if !t.starts_with("--") || l.len() == t.len() {
            continue;
        }
        let flag: String = t.chars().take_while(|c| !c.is_whitespace() && *c != '=' && *c != '<' && *c != '[').collect();
        if flag.len() < 4 || v.iter().any(|x| x.0 == flag) {
            continue;
        }
        let budget = prof.budget_prefixes.iter().any(|p| flag.starts_with(p.as_str())) || prof.budget_flags.contains(&flag);
        let takes_value = t[flag.len()..].trim_start().starts_with('<');
        if budget && takes_value {
            v.push((flag, "budget".into(), "1".into()));
            continue;
        }
        if let (Some(a), Some(b)) = (t.find('<'), t.find('>')) {
            if b > a && t[a + 1..b].contains('|') {
                let choices: Vec<&str> = t[a + 1..b].split('|').collect();
                let desc = t[b + 1..].to_lowercase();
                if let Some(c) = choices.iter().find(|c| {
                    let c = c.to_lowercase();
                    desc.contains(&format!("omit for {c}")) || desc.contains(&format!("default: {c}")) || desc.contains(&format!("(default {c})")) || desc.contains(&format!("defaults to {c}"))
                }) {
                    v.push((flag, "enum".into(), c.to_string()));
                }
            }
        }
    }
    v
}

/// The parts used at a rung of the ladder, from what the help offers.
pub fn parts_at(level: u8, offered: &[String], specs: bool, prof: &FlagProfile) -> (Vec<String>, bool) {
    let Some(want) = prof.ladder.get(usize::from(level).min(prof.ladder.len().saturating_sub(1))) else { return (vec![], false) };
    let p: Vec<String> = offered.iter().filter(|x| want.contains(x)).cloned().collect();
    (p, specs && level <= prof.specs_max_rung)
}

/// The rung at which a slow skill starts (the last one: the fewest replays).
pub fn last_rung(prof: &FlagProfile) -> u8 {
    u8::try_from(prof.ladder.len().saturating_sub(1)).unwrap_or(u8::MAX)
}

/// The environment the call recorder keeps: PATH, the program's own
/// `<BIN>_*` variables and the run config's `env_keep`.
fn envkeep(bin: &str, keep: &[String]) -> (String, String) {
    let mut v = vec![format!("{}_[A-Z0-9_]*", bin_var(bin))];
    v.extend(keep.iter().filter(|k| k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).cloned());
    v.push("PATH".into());
    let list = v.iter().map(|x| x.replace("[A-Z0-9_]*", "*")).collect::<Vec<_>>().join("/");
    (v.join("|"), list)
}

pub fn flags_sh(bin: &str, parts: &[String], specs: &[(String, String, String)], prof: &FlagProfile, env_keep: &[String]) -> String {
    let mut t = TPL.to_string();
    let on: Vec<&FlagPart> = prof.parts.iter().filter(|p| parts.contains(&p.id)).collect();
    let mut b: Vec<String> = prof.base_drop.clone();
    let mut v: Vec<String> = vec![];
    for p in &on {
        b.extend(p.drop_bool.iter().cloned());
        v.extend(p.drop_val.iter().cloned());
    }
    v.extend(specs.iter().map(|s| s.0.clone()));
    let mut seen = HashSet::new();
    v.retain(|x| seen.insert(x.clone()));
    let replay = on.iter().any(|p| p.slot != "static") || !specs.is_empty();
    if replay {
        t = t.replace("@@DROP1@@", &serde_json::to_string(&b).unwrap_or_default()).replace("@@DROP2@@", &serde_json::to_string(&v).unwrap_or_default());
        t = t.replace("#@@REPLAY_START@@\n", "").replace("#@@REPLAY_END@@\n", "");
    } else if let (Some(a), Some(e)) = (t.find("#@@REPLAY_START@@\n"), t.find("#@@REPLAY_END@@\n")) {
        t = format!("{}{}", &t[..a], &t[e + "#@@REPLAY_END@@\n".len()..]);
    }
    let mut fl: Vec<String> = on.iter().flat_map(|p| p.listed.iter().cloned()).collect();
    fl.extend(specs.iter().map(|s| format!("{} {}", s.0, s.2)));
    t = t.replace("#@@FLAGLIST@@", &format!("#                         {}", fl.join(", ")));
    let slot = |k: &str| -> String { on.iter().filter(|p| p.slot == k).map(|p| p.script.as_str()).collect::<String>() };
    t = t.replace("#@@STATIC@@\n", &slot("static"));
    t = t.replace("#@@R1@@\n", &slot("r1"));
    // r2 parts are exclusive: the first one offered at this rung.
    let r2 = on.iter().find(|p| p.slot == "r2").map(|p| p.script.clone()).unwrap_or_default();
    let mut rest = format!("{r2}{}", slot("r3"));
    if !specs.is_empty() {
        rest.push_str(&prof.spec_script.replace("@@SPECS@@", &specs.iter().map(|s| format!("\"{}={}\"", s.0, s.2)).collect::<Vec<_>>().join(" ")));
    }
    t = t.replace("#@@R2@@\n", &if rest.is_empty() { String::new() } else { format!("{}{rest}", prof.need_ok) });
    t = t.replace("#@@R3@@\n", "");
    let (keep, list) = envkeep(bin, env_keep);
    t = t.replace("@@ENVKEEP_LIST@@", &list).replace("@@ENVKEEP@@", &keep).replace("@@OUTOPT@@", &prof.output_opts);
    t.replace("@@BIN@@", bin)
}

fn usage_of(help: &str, id: &str) -> String {
    for l in help.lines() {
        if let Some(u) = l.strip_prefix("Usage: ") {
            if u.starts_with(id) {
                return u.replace(" [options]", "").trim().to_string();
            }
        }
    }
    id.to_string()
}

pub fn section(id: &str, help: &str, parts: &[String], specs: &[(String, String, String)], prof: &FlagProfile) -> String {
    let u = usage_of(help, id);
    let mut out = vec![
        String::new(),
        "## Output flags (scripts/flags.sh)".to_string(),
        "The program's global output flags work on this skill's call as well. `scripts/verify.sh` records the call it makes and `scripts/flags.sh` replays it with each flag and checks the output:".to_string(),
        "```bash".to_string(),
    ];
    let on: Vec<&FlagPart> = prof.parts.iter().filter(|p| parts.contains(&p.id)).collect();
    let fill = |l: &str| l.replace("{u}", &u).replace("{id}", id);
    for p in on.iter().filter(|p| !p.last) {
        out.extend(p.usage.iter().map(|l| fill(l)));
    }
    for s in specs {
        out.push(fill(&prof.spec_usage).replace("{flag}", &s.0).replace("{value}", &s.2));
    }
    for p in on.iter().filter(|p| p.last) {
        out.extend(p.usage.iter().map(|l| fill(l)));
    }
    out.push("```".to_string());
    for p in on.iter().filter(|p| !p.last) {
        out.extend(p.notes.iter().cloned());
    }
    for p in on.iter().filter(|p| p.last) {
        out.extend(p.notes.iter().cloned());
    }
    if specs.iter().any(|s| s.1 == "budget") && !prof.budget_note.is_empty() {
        out.push(prof.budget_note.clone());
    }
    out.join("\n") + "\n"
}

/// The new verify.sh: record the skill's own calls, then replay them.
/// None when the script has no `set -euo pipefail` line to anchor on.
/// The shell variable a script may hold the program in (`REA` for `rea`).
fn bin_var(bin: &str) -> String {
    bin.to_uppercase().replace('-', "_")
}

/// The script runs `<bin> <cmd>` itself or through `$BIN` / `${BIN}`.
pub fn calls_cmd(text: &str, bin: &str, cmd: &str) -> bool {
    let var = bin_var(bin);
    cov::has_token(text, &format!("{bin} {cmd}")) || [format!("${var} {cmd}"), format!("${{{var}}} {cmd}"), format!("\"${var}\" {cmd}"), format!("\"${{{var}}}\" {cmd}")].iter().any(|p| cov::has_token(text, p))
}

pub fn wrap_verify(v: &str, cmd: &str, bin: &str) -> Option<String> {
    let anchor = "set -euo pipefail\n";
    let i = v.find(anchor)? + anchor.len();
    let var = bin_var(bin);
    // A script that keeps the program in $BIN (default some other launcher)
    // is pointed at the recorded wrapper, so its calls are replayed too.
    let via_var = if v.contains(&format!("{var}=${{{var}:-")) { format!("export {var}={bin}\n") } else { String::new() };
    let head = format!("# Output flags: record this skill's own calls; scripts/flags.sh replays them below with the global flags.\nFLAGS_SH=\"$(cd \"$(dirname \"$0\")\" && pwd)/flags.sh\"; FLAGS_DIR=$(mktemp -d)\nbash \"$FLAGS_SH\" --shim \"$FLAGS_DIR\"; export PATH=\"$FLAGS_DIR:$PATH\"\n{via_var}");
    let tail = format!("bash \"$FLAGS_SH\" {cmd} \"$FLAGS_DIR\"\nrm -rf \"$FLAGS_DIR\"\n");
    let mut body = v[i..].trim_end_matches('\n').to_string();
    // A final `exit 0` would skip the replay: put the replay before it.
    let mut end = String::new();
    if let Some(last) = body.lines().last() {
        if last.trim() == "exit 0" {
            end = format!("{}\n", last);
            let cut = body.len() - last.len();
            body = body[..cut].trim_end_matches('\n').to_string();
        }
    }
    Some(format!("{}{head}{body}\n{tail}{end}", &v[..i]))
}

/// Gear the cartridge's Quick Load cache carries: top-level gear folders
/// and the `case` labels of every gear.sh (the tools it sets up).
pub fn gear_tools(gear_dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    let Ok(rd) = std::fs::read_dir(gear_dir) else { return v };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_lowercase();
        if e.path().is_dir() {
            v.push(n.clone());
            if let Ok(sh) = std::fs::read_to_string(e.path().join("gear.sh")) {
                for l in sh.lines() {
                    let t = l.trim();
                    if let Some((lbl, _)) = t.split_once(')') {
                        if !lbl.is_empty() && lbl.chars().all(|c| c.is_ascii_alphanumeric() || c == '|' || c == '-') {
                            v.extend(lbl.split('|').map(|s| s.to_string()));
                        }
                    }
                }
            }
        }
    }
    if v.iter().any(|x| x == "jdk") {
        v.push("java".into());
    }
    if v.iter().any(|x| x == "binutils") {
        v.extend(["objdump".into(), "readelf".into()]);
    }
    if v.iter().any(|x| x == "sigrok") {
        v.push("sigrok-cli".into());
    }
    v.retain(|x| x != "shared" && x.len() > 1);
    v.sort();
    v.dedup();
    v
}

/// The gear a `needs` note asks for that the cache has (empty: none, or
/// the need is on this run's unreachable list).
pub fn gear_match_in(note: &str, gear: &[String], unreachable: &[String]) -> Vec<String> {
    if super::super::runconfig::unreachable_in(note, unreachable) {
        return vec![];
    }
    let n = note.to_lowercase();
    gear.iter().filter(|g| cov::has_token(&n, g)).cloned().collect()
}

/// This run's unreachable need words (run config + host detection + the
/// run's `unreachable_ignore`).
fn run_unreachable(root: &Path, slug: &str, o: &ReplayOpts) -> Vec<String> {
    let cfg = super::super::runconfig::load_or_default(root, slug);
    let reach = super::super::runconfig::detect(&cfg);
    super::super::runconfig::unreachable_words(&cfg, &o.unreachable_ignore, &reach)
}

// ------------------------------------------------------------------ the job

fn lib_counts(root: &Path, slug: &str) -> BTreeMap<String, usize> {
    let mut m = BTreeMap::new();
    for k in library(root).into_iter().filter(|k| k.slug == slug) {
        *m.entry(k.status).or_insert(0) += 1;
    }
    m
}

fn row(pass: usize, label: &str, c: &Coverage, root: &Path, slug: &str) -> PassRow {
    let g = |k: &str| c.groups.iter().find(|x| x.kind == k).cloned().unwrap_or_default();
    let (f, m) = (g("flag"), g("command"));
    PassRow {
        pass,
        label: label.into(),
        score: c.score,
        proven_score: c.proven_score,
        flag_total: f.total,
        flag_both: f.both,
        flag_proven: f.proven,
        cmd_total: m.total,
        cmd_both: m.both,
        cmd_proven: m.proven,
        lib: lib_counts(root, slug),
        at_ms: crate::cartridge::now_ms(),
        ..Default::default()
    }
}

fn row_line(r: &PassRow) -> String {
    format!(
        "pass {} ({}): covered {}% / proven {}%; flags {}/{}/{}; commands {}/{}/{}; library {}",
        r.pass,
        r.label,
        r.score,
        r.proven_score,
        r.flag_total,
        r.flag_both,
        r.flag_proven,
        r.cmd_total,
        r.cmd_both,
        r.cmd_proven,
        r.lib.iter().map(|(k, v)| format!("{v} {k}")).collect::<Vec<_>>().join(", ")
    )
}

fn write_report(shadow: &Path, slug: &str, st: &MasteryState) {
    let mut m = format!("# REPLAY: {slug} (shadow library `{}`)\n\n| pass | stage | covered % | proven % | flags both | flags proven | cmds both | cmds proven | pass | needs | fail | untested | flag-staged | flag kept | gear→P2 | fix→P2 |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n", shadow.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
    for r in &st.passes {
        let c = |k: &str| r.lib.get(k).copied().unwrap_or(0);
        m.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            r.pass,
            r.label,
            r.score,
            r.proven_score,
            r.flag_both,
            r.flag_proven,
            r.cmd_both,
            r.cmd_proven,
            c("pass"),
            c("needs"),
            c("fail"),
            c("untested"),
            r.flag_staged,
            r.flag_kept,
            r.gear,
            r.fixed
        ));
    }
    let _ = std::fs::write(shadow.join(REPORTS).join(format!("{slug}.replay.md")), m);
    let _ = std::fs::write(shadow.join(REPORTS).join(format!("{slug}.replay.json")), serde_json::to_string_pretty(&st.passes).unwrap_or_default());
}

impl Miner {
    async fn hit_usage_limit(&self, since: usize) -> bool {
        let s = self.status.lock().await;
        let n = s.log.len();
        s.log[n.saturating_sub(since.min(n))..].iter().any(|l| l.contains("usage limit") || l.contains("ran out of Claude usage") || l.contains("ran out of OpenRouter usage"))
    }

    /// One batch through the worker queue; returns how many log lines it wrote.
    #[allow(clippy::too_many_arguments)]
    async fn mastery_batch(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, slug: &str, kind: BatchKind, names: &[String], p2: bool, workers: Option<usize>, hint: &str) -> usize {
        let before = self.status.lock().await.log.len();
        *self.hint.lock().unwrap() = hint.to_string();
        let r = self.run_batch(sandbox, manager, kernel, slug, kind, names, p2, workers, BoxLease::new()).await;
        self.hint.lock().unwrap().clear();
        for id in sandbox.reap_orphans().await {
            self.log(format!("{slug}: ejected box {id}, which the batch left behind")).await;
        }
        if let Err(e) = r {
            self.log(format!("{slug}: replay batch stopped: {e}")).await;
        }
        let after = self.status.lock().await.log.len();
        after.saturating_sub(before).max(1)
    }

    /// One run of the mining pipeline into the shadow (it resumes at the
    /// next unmined vein), then the fixed surface is put back. Returns
    /// (new skills, usage limit hit).
    #[allow(clippy::too_many_arguments)]
    async fn replay_mine(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, slug: &str, o: &ReplayOpts, shadow: &Path, pass: usize, label: &str, st: &mut MasteryState) -> (usize, bool) {
        let root = manager.root().to_path_buf();
        let surface_name = format!("{slug}.surface.json");
        let real = root.join(real_lib());
        let count = || library(&root).into_iter().filter(|k| k.slug == slug).count();
        let n0 = count();
        self.phase("replay: mining").await;
        let before = self.status.lock().await.log.len();
        self.wet_cap.store(o.wet_steps, std::sync::atomic::Ordering::SeqCst);
        self.set_v2(o.v2, o.compile_only, o.wait_reset);
        let ab = o.lean || o.tools || o.measure;
        if ab {
            self.set_modes(o.lean, o.tools, true, o.wet_batches);
        }
        let t_run = std::time::Instant::now();
        let r = Box::pin(self.mine_one(sandbox, manager, kernel, &Job::Slug(slug.to_string()))).await;
        if ab {
            let stats = self.ab_stats();
            let line = ab_report(&root, shadow, slug, o, label, &stats, t_run.elapsed().as_millis() as u64);
            self.log(format!("{slug}: A/B {line}")).await;
            self.set_modes(false, false, false, 0);
        }
        self.set_v2(false, false, false);
        self.wet_cap.store(0, std::sync::atomic::Ordering::SeqCst);
        for id in sandbox.reap_orphans().await {
            self.log(format!("{slug}: ejected box {id}, which mining left behind")).await;
        }
        let n1 = count();
        match &r {
            Ok(n) => self.log(format!("{slug}: REPLAY mining wrote {n} skills to the shadow ({} new)", n1.saturating_sub(n0))).await,
            Err(e) => self.log(format!("{slug}: REPLAY mining stopped: {e}")).await,
        }
        // Keep the mining run's own scan, score against the baseline's.
        let _ = std::fs::rename(shadow.join(REPORTS).join(&surface_name), shadow.join(REPORTS).join(format!("{slug}.surface.mined.json")));
        let gap_surface = shadow.join(REPORTS).join(format!("{slug}.surface.gap.json"));
        let probe_surface = shadow.join(REPORTS).join(format!("{slug}.surface.probe.json"));
        let copied = if o.probe && probe_surface.is_file() {
            // Probe stage: the surface with the probe items (and the nested level).
            std::fs::copy(&probe_surface, shadow.join(REPORTS).join(&surface_name)).is_ok()
        } else if o.gap_loop && gap_surface.is_file() {
            // Gap loop: the surface it scores against (with the nested level).
            std::fs::copy(&gap_surface, shadow.join(REPORTS).join(&surface_name)).is_ok()
        } else {
            o.real_surface && std::fs::copy(real.join(REPORTS).join(&surface_name), shadow.join(REPORTS).join(&surface_name)).is_ok()
        };
        if !copied {
            let _ = std::fs::copy(shadow.join(REPORTS).join(format!("{slug}.surface.mined.json")), shadow.join(REPORTS).join(&surface_name));
        }
        st.mine_runs += 1;
        st.last_mine_new = Some(n1.saturating_sub(n0));
        let since = self.status.lock().await.log.len().saturating_sub(before);
        let c = cov::compute(&root, slug);
        st.passes.push(row(pass, label, &c, &root, slug));
        self.log(format!("{slug}: REPLAY {}", row_line(st.passes.last().unwrap()))).await;
        save_state(shadow, slug, st);
        write_report(shadow, slug, st);
        (n1.saturating_sub(n0), self.hit_usage_limit(since + 1).await)
    }

    pub(super) async fn replay(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, slug: &str, o: &ReplayOpts) -> Result<usize> {
        // Scripts byproduct: this run's verifies only (reset when it ends).
        self.proven_scripts.store(o.proven_scripts, std::sync::atomic::Ordering::SeqCst);
        self.bad_reply_nudge.store(o.bad_reply_nudge, std::sync::atomic::Ordering::SeqCst);
        if o.gap_loop && o.intent_loop {
            // One budget for the whole invocation: run > intent, with a reserve.
            use crate::sandbox::spendcap::{Allowance, SpendBook};
            if let Ok(mut l) = self.intent_ledger.lock() {
                *l = Some(SpendBook::new(Allowance::of(o.intent_budget_tokens, o.intent_budget_turns), Allowance::of(0, o.intent_turns.max(1) as u64), o.intent_reserve_pct));
            }
        }
        let r = Box::pin(self.replay_run(sandbox, manager, kernel, slug, o)).await;
        self.proven_scripts.store(false, std::sync::atomic::Ordering::SeqCst);
        self.bad_reply_nudge.store(false, std::sync::atomic::Ordering::SeqCst);
        if o.gap_loop && o.intent_loop {
            self.log(format!("{slug}: REPLAY intent budget: {}", self.ledger_summary())).await;
        }
        self.intent_on.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut l) = self.intent_ledger.lock() {
            *l = None;
        }
        if let Ok(mut g) = self.intents.lock() {
            *g = None;
        }
        // INDEX time (after mining, never during it): categories, rank and
        // labels of the shadow library; no status changes, no proof changes.
        let (n, changed) = super::super::skillindex::write(manager.root());
        self.log(format!("{slug}: REPLAY index: {n} skill(s) indexed, {changed} SKILL.md categor(ies) written ({}/index.json)", lib_dir())).await;
        r
    }

    async fn replay_run(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, slug: &str, o: &ReplayOpts) -> Result<usize> {
        let lib = lib_dir();
        if !super::in_bench() || lib == real_lib() || !valid_bench_name(&lib) {
            return Err(Error::Other("REPLAY runs only in a shadow library (.skill-library-<name>)".into()));
        }
        let root = manager.root().to_path_buf();
        let shadow = root.join(&lib);
        let real = root.join(real_lib());
        if o.from_zero && shadow.exists() {
            let aside = root.join(format!("{lib}.old-{}", crate::cartridge::now_ms()));
            std::fs::rename(&shadow, &aside)?;
            self.log(format!("{slug}: REPLAY: the previous shadow library was kept aside as {}", aside.display())).await;
        }
        std::fs::create_dir_all(shadow.join(SKILLS))?;
        std::fs::create_dir_all(shadow.join(REPORTS))?;
        if o.seed_from_real && o.from_zero {
            let n = seed_from_real(&real, &shadow)?;
            self.log(format!("{slug}: REPLAY: {lib} starts as a copy of the real library's skills ({n} skills copied; the real library is only read)")).await;
        }
        let surface_name = format!("{slug}.surface.json");
        let copy_surface = || -> bool {
            o.real_surface && std::fs::copy(real.join(REPORTS).join(&surface_name), shadow.join(REPORTS).join(&surface_name)).is_ok()
        };
        let have = copy_surface();
        self.log(format!(
            "{slug}: REPLAY into {lib} ({}; {}){}",
            if o.from_zero { "from zero" } else { "on the existing shadow" },
            if have { "scored against the real library's saved surface" } else { "scored against its own scan" },
            if o.mine { "; mining first" } else { "" }
        ))
        .await;

        let mut st = if o.from_zero { MasteryState::default() } else { load_state(&shadow, slug) };
        if o.mine && !self.stop.load(std::sync::atomic::Ordering::SeqCst) {
            let (_, limit) = self.replay_mine(sandbox, manager, kernel, slug, o, &shadow, 0, if o.from_zero { "mined from zero" } else { "mining resumed" }, &mut st).await;
            if limit {
                self.log(format!("{slug}: REPLAY stops: the Claude usage limit was hit during mining. Everything so far is in {lib}.")).await;
                return Ok(library(&root).into_iter().filter(|k| k.slug == slug).count());
            }
        }

        if (o.gap_loop || o.probe) && !self.stop.load(std::sync::atomic::Ordering::SeqCst) {
            self.gap_prescan(sandbox, manager, kernel, slug, o, &shadow).await;
        }
        let surface = cov::load_surface(&root, slug).ok_or_else(|| Error::Other("no saved surface to score against: run a coverage scan first".into()))?;
        let help_of: HashMap<String, String> = surface.command_help.iter().cloned().collect();
        let gear = gear_tools(&sandbox.cache_dir(slug).join("files").join(".dos").join("gear"));
        self.log(format!("{slug}: REPLAY gear in the Quick Load cache: {}", if gear.is_empty() { "none".into() } else { gear.join(", ") })).await;
        // The cartridge's run config (fail loud: a broken file stops the run).
        let cfg: RunConfig = super::super::runconfig::load(&root, slug).map_err(Error::Other)?;
        let reach = super::super::runconfig::detect(&cfg);
        self.log(format!("{slug}: REPLAY reachability: {}", super::super::runconfig::reach_report(&cfg, &reach))).await;
        let unr = super::super::runconfig::unreachable_words(&cfg, &o.unreachable_ignore, &reach);
        if cfg.flag_profile.is_none() {
            self.log(format!("{slug}: REPLAY flag stage: no flag profile in the run config ({}); the stage is skipped", super::super::runconfig::config_path(&root, slug).display())).await;
        }

        let mut score = cov::compute(&root, slug);
        if o.gap_loop && o.gap_backfill {
            let ran: std::collections::BTreeSet<String> = super::load_veins_done(&root, slug, "wet").into_iter().collect();
            let n = gaploop::backfill_tries(&mut st.gap, &score, &ran);
            save_state(&shadow, slug, &st);
            self.log(format!("{slug}: REPLAY gap loop: back-filled a try for {n} item(s) whose vein ran in the last pass")).await;
        }
        if st.passes.is_empty() {
            st.passes.push(row(0, "start", &score, &root, slug));
        }
        let first = st.passes.last().map(|r| r.pass).unwrap_or(0) + 1;
        let mut gap_row: Option<GapPassRow> = None;
        let mut gap_stopped = false;
        for pass in first..first + o.passes {
            if self.stop.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            let start = score.proven_score;
            let mut prow = PassRow::default();
            let mut log_used = 0usize;
            if o.shared_flag_sweep && !self.stop.load(std::sync::atomic::Ordering::SeqCst) {
                // 0a. TEMPORARY SHARED-FLAG SWEEP (no model), before anything
                //     spends the model, so the gap veins plan without what it proved.
                log_used += self.sweep_stage(sandbox, manager, kernel, slug, o, &shadow, &surface, &score, &mut st).await;
                score = cov::compute(&root, slug);
            }
            if o.gap_loop {
                // 0. GAP VEINS: the open gaps become targeted veins (no model).
                match self.gap_veins(sandbox, manager, kernel, slug, o, &shadow, pass, &surface, &mut score, &mut st, &mut log_used).await {
                    Ok(r) => gap_row = Some(r),
                    Err(r) => {
                        gap_row = Some(r);
                        gap_stopped = true;
                        break;
                    }
                }
            } else {
            // 0. GAP MINE: commands no wet skill covers yet go back to the
            //     mining pipeline, which resumes at the next unmined vein
            //     (its own wet, dry and prove stages included).
            let cmd_gaps = score.items.iter().filter(|i| i.kind == "command" && i.wet.is_empty()).count();
            let dry_gaps = score.items.iter().filter(|i| i.kind == "command" && !i.wet.is_empty() && i.dry.is_empty()).count();
            if o.p2 && (cmd_gaps > 0 || dry_gaps > 0) && st.last_mine_new != Some(0) && !self.stop.load(std::sync::atomic::Ordering::SeqCst) {
                self.log(format!("{slug}: REPLAY pass {pass}: gap mine: {cmd_gaps} commands have no wet skill, {dry_gaps} no dry; resuming the mining pipeline")).await;
                let (_, limit) = self.replay_mine(sandbox, manager, kernel, slug, o, &shadow, pass, "gap mine", &mut st).await;
                if limit {
                    self.log(format!("{slug}: REPLAY stops at pass {pass}: Claude usage limit")).await;
                    break;
                }
                score = cov::compute(&root, slug);
            }
            }
            // 1. GAP SCAN
            self.phase(&format!("replay pass {pass}: gap scan")).await;
            let _ = std::fs::write(shadow.join(REPORTS).join(format!("{slug}.gaps-{pass}.md")), cov::markdown(&self.overlay(o, &score, &st)));
            let unproven_flags: Vec<&cov::Item> = score.items.iter().filter(|i| i.kind == "flag" && !i.proven).collect();
            let mut by_cmd: BTreeMap<String, usize> = BTreeMap::new();
            for i in &unproven_flags {
                // id is "<bin> <command> --flag"
                if let Some(p) = i.id.rfind(" --") {
                    *by_cmd.entry(i.id[..p].to_string()).or_default() += 1;
                }
            }
            self.log(format!("{slug}: REPLAY pass {pass}: {} gaps, {} unproven flags across {} commands", score.gaps.len(), unproven_flags.len(), by_cmd.len())).await;

            // 2. FLAG COVERAGE + FIX ladder + RE-PROVE (no model)
            self.phase(&format!("replay pass {pass}: flag coverage")).await;
            let lib_dir_p = shadow.join(SKILLS);
            let before_dir = shadow.join(BEFORE_DIR);
            // Before-copies are this stage's own: none left from an earlier run.
            let _ = std::fs::remove_dir_all(&before_dir);
            let proof_of = |n: &str| -> Option<String> { Some(flag_memo(&lib_dir_p.join(n))) };
            let skills: Vec<super::MinedSkill> = library(&root).into_iter().filter(|k| k.slug == slug).collect();
            let text_of = |n: &str| -> String {
                let s = lib_dir_p.join(n).join("scripts");
                format!("{}\n{}", std::fs::read_to_string(s.join("verify.sh")).unwrap_or_default(), std::fs::read_to_string(s.join("run.sh")).unwrap_or_default())
            };
            let ms_of = |n: &str| -> u64 { std::fs::read_to_string(lib_dir_p.join(n).join("assets").join(super::VERIFY_MS_FILE)).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0) };
            let mut taken: HashSet<String> = st.cmd.keys().cloned().collect();
            let mut staged: Vec<String> = vec![];
            let no_prof = FlagProfile::default();
            let prof = cfg.flag_profile.as_ref().unwrap_or(&no_prof);
            let top = last_rung(prof);
            for cmd_id in by_cmd.keys().filter(|_| cfg.flag_profile.is_some()) {
                let help = help_of.get(cmd_id).cloned().unwrap_or_default();
                let offered = parts_for(&help, prof);
                if offered.is_empty() {
                    continue;
                }
                for dry in [false, true] {
                    let mut cands: Vec<&super::MinedSkill> = skills
                        .iter()
                        .filter(|k| (k.kind == "dry") == dry && k.status == "pass" && !taken.contains(&k.name))
                        .filter(|k| !lib_dir_p.join(&k.name).join("scripts").join("flags.sh").exists() && lib_dir_p.join(&k.name).join("scripts").join("verify.sh").is_file())
                        // Given up on before, and unchanged since: not again.
                        .filter(|k| !st.flag_gave_up.get(&k.name).is_some_and(|p| proof_of(&k.name).as_ref() == Some(p)))
                        // TEMPORARY sweep: a skill the sweep wrapped is left to it.
                        .filter(|k| !lib_dir_p.join(&k.name).join("scripts").join(sweep::SWEEP_SH).exists())
                        .filter(|k| cmd_id.split_once(' ').is_some_and(|(b, c)| calls_cmd(&text_of(&k.name), b, c)))
                        .collect();
                    cands.sort_by_key(|k| (ms_of(&k.name), k.name.clone()));
                    let Some(k) = cands.first() else { continue };
                    let name = k.name.clone();
                    let level = if ms_of(&name) > SLOW_VERIFY_MS { top } else { 0 };
                    if self.stage_flags(&lib_dir_p, &before_dir, &name, cmd_id, &help, level, prof, &cfg.env_keep) {
                        st.level.insert(name.clone(), level);
                        st.cmd.insert(name.clone(), cmd_id.clone());
                        taken.insert(name.clone());
                        staged.push(name);
                    }
                }
            }
            prow.flag_staged = staged.len();
            self.log(format!("{slug}: REPLAY pass {pass}: flag stage wrote scripts/flags.sh into {} skills", staged.len())).await;
            let mut round = staged.clone();
            let mut kept = 0usize;
            let mut restored: HashSet<String> = HashSet::new();
            for _rung in 0..=top {
                if round.is_empty() || self.stop.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                self.phase(&format!("replay pass {pass}: re-proving {} flag-staged skills", round.len())).await;
                log_used += self.mastery_batch(sandbox, manager, kernel, slug, BatchKind::Retest, &round, false, o.workers, "").await;
                let mut next = vec![];
                for n in &round {
                    if restored.contains(n) {
                        // Restored and re-proved as it was: done.
                        continue;
                    }
                    let md = std::fs::read_to_string(lib_dir_p.join(n).join("SKILL.md")).unwrap_or_default();
                    let status = status_of(&parse_front(&md));
                    let vlog = std::fs::read_to_string(lib_dir_p.join(n).join("assets").join("verify.log")).unwrap_or_default();
                    let cmd_id = st.cmd.get(n).cloned().unwrap_or_default();
                    let tested = !vlog.is_empty();
                    if !tested {
                        // Not re-tested (stopped, usage limit): restore it as it was.
                        self.restore_before(&lib_dir_p, &before_dir, n);
                        st.level.insert(n.clone(), top + 1);
                        continue;
                    }
                    if status == "pass" && vlog.contains(&format!("FLAGS OK: {cmd_id}")) {
                        kept += 1;
                        continue;
                    }
                    let lv = st.level.get(n).copied().unwrap_or(0) + 1;
                    st.level.insert(n.clone(), lv);
                    let help = help_of.get(&cmd_id).cloned().unwrap_or_default();
                    if lv > top || !self.stage_flags(&lib_dir_p, &before_dir, n, &cmd_id, &help, lv, prof, &cfg.env_keep) {
                        // Give up on flags for this skill: put it back as it
                        // was, and re-prove it so its status is a fresh run.
                        self.restore_before(&lib_dir_p, &before_dir, n);
                        st.level.insert(n.clone(), top + 1);
                        st.cmd.remove(n);
                        if let Some(p) = proof_of(n) {
                            st.flag_gave_up.insert(n.clone(), p);
                        }
                        restored.insert(n.clone());
                        next.push(n.clone());
                    } else {
                        next.push(n.clone());
                    }
                }
                round = next;
                save_state(&shadow, slug, &st);
            }
            prow.flag_kept = kept;
            if self.hit_usage_limit(log_used).await {
                self.log(format!("{slug}: REPLAY stops at pass {pass}: Claude usage limit")).await;
                break;
            }

            // 3. GEAR CHECK (model)
            if o.p2 && !self.stop.load(std::sync::atomic::Ordering::SeqCst) {
                self.phase(&format!("replay pass {pass}: gear check")).await;
                let skills = library(&root).into_iter().filter(|k| k.slug == slug).collect::<Vec<_>>();
                let mut gear_fix: Vec<(String, Vec<String>)> = skills
                    .iter()
                    .filter(|k| k.status == "needs" && !st.gear_tried.contains(&k.name))
                    .map(|k| (k.name.clone(), gear_match_in(&k.note, &gear, &unr)))
                    .filter(|(_, g)| !g.is_empty())
                    .collect();
                gear_fix.truncate(P2_PER_PASS);
                prow.gear = gear_fix.len();
                if !gear_fix.is_empty() {
                    let names: Vec<String> = gear_fix.iter().map(|x| x.0.clone()).collect();
                    let tools: Vec<String> = {
                        let mut t: Vec<String> = gear_fix.iter().flat_map(|x| x.1.clone()).collect();
                        t.sort();
                        t.dedup();
                        t
                    };
                    self.log(format!("{slug}: REPLAY pass {pass}: gear check: {} needs-gear skills can use gear the box has ({})", names.len(), tools.join(", "))).await;
                    let hint = format!(
                        "This skill is marked as needing gear that this box HAS: {}. {}Other tools come from the shared gear cache /cartridge/.dos/gear/shared: copy /cartridge/.dos/gear/shared/gear.sh into the skill as scripts/gear.sh, source it from scripts/run.sh and call `gear <tool>` (it unpacks the tool and exports the program's *_COMMAND settings). Nothing may be downloaded. Write scripts/run.sh and scripts/verify.sh that really run the job on a small real input, drop skillbridge-needs once it runs, and keep the SKILL.md Steps matching the scripts.",
                        tools.join(", "),
                        cfg.gear_hint.as_deref().map(|h| format!("{} ", h.trim())).unwrap_or_default()
                    );
                    log_used += self.mastery_batch(sandbox, manager, kernel, slug, BatchKind::Retest, &names, true, o.workers, &hint).await;
                    st.gear_tried.extend(names);
                    save_state(&shadow, slug, &st);
                }
                // NEEDS VERIFY: a needs claim the box plausibly meets is not
                // trusted: the skill goes back to P2 once to be proved by a
                // real run (its verify then decides: pass, fail -> fix, or
                // needs when the run fails for lack of that gear).
                if !self.stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let recipe_secrets = manager.load(slug).map(|ws| super::super::autoplay::plan(&ws.dir, ws.manifest.sandbox.as_ref()).spec.secrets).unwrap_or_default();
                    let bg = super::super::needsverify::box_gear(&cfg, &recipe_secrets, Some(&sandbox.cache_dir(slug).join("files")));
                    let taken: HashSet<String> = gear_fix.iter().map(|x| x.0.clone()).collect();
                    let mut prove: Vec<String> = vec![];
                    let (mut kept, mut tried) = (0usize, 0usize);
                    for k in library(&root).into_iter().filter(|k| k.slug == slug && k.status == "needs" && !taken.contains(&k.name)) {
                        if st.needs_tried.contains(&k.name) {
                            tried += 1;
                            continue;
                        }
                        let v = super::super::needsverify::classify(&k.note, &bg);
                        self.log(super::super::needsverify::log_line(&k.name, &k.note, &bg, &v)).await;
                        if v.decision == super::super::needsverify::Decision::Prove {
                            prove.push(k.name);
                        } else {
                            kept += 1;
                        }
                    }
                    let left = P2_PER_PASS.saturating_sub(gear_fix.len());
                    let later = prove.len().saturating_sub(left);
                    prove.truncate(left);
                    self.log(format!("{slug}: REPLAY pass {pass}: needs verify: {} claim(s) the box plausibly meets go back to be proved, {kept} kept as needs, {tried} already tried{}", prove.len(), if later > 0 { format!(", {later} wait for the next pass") } else { String::new() })).await;
                    if !prove.is_empty() {
                        prow.gear += prove.len();
                        let hint = super::super::needsverify::prove_hint(&bg, cfg.gear_hint.as_deref());
                        log_used += self.mastery_batch(sandbox, manager, kernel, slug, BatchKind::Retest, &prove, true, o.workers, &hint).await;
                        st.needs_tried.extend(prove);
                        save_state(&shadow, slug, &st);
                    }
                }
                if self.hit_usage_limit(log_used).await {
                    self.log(format!("{slug}: REPLAY stops at pass {pass}: Claude usage limit")).await;
                    break;
                }

                // 4. FIX failed skills (model), then PROVE untested ones.
                self.phase(&format!("replay pass {pass}: fix")).await;
                let mut fails: Vec<String> = library(&root)
                    .into_iter()
                    .filter(|k| k.slug == slug && k.status == "fail" && !st.fix_tried.contains(&k.name) && !super::super::runconfig::unreachable_in(&k.note, &unr))
                    .map(|k| k.name)
                    .collect();
                fails.truncate(P2_PER_PASS);
                prow.fixed = fails.len();
                if !fails.is_empty() {
                    self.log(format!("{slug}: REPLAY pass {pass}: fix: {} failed skills go back to P2 with their failure", fails.len())).await;
                    let hint = "SkillBridge's own run of this skill failed; the reason is in its front matter (skillbridge-fail) and in assets/verify.log. Find the real cause in the box, fix scripts/run.sh and scripts/verify.sh (and the SKILL.md Steps to match) so verify.sh proves the job on a small real input. Never fake output or weaken the checks.";
                    log_used += self.mastery_batch(sandbox, manager, kernel, slug, BatchKind::Retest, &fails, true, o.workers, hint).await;
                    st.fix_tried.extend(fails);
                    save_state(&shadow, slug, &st);
                }
                if library(&root).iter().any(|k| k.slug == slug && k.status == "untested") {
                    self.phase(&format!("replay pass {pass}: proving untested skills")).await;
                    log_used += self.mastery_batch(sandbox, manager, kernel, slug, BatchKind::Prove, &[], true, o.workers, "").await;
                }
                if self.hit_usage_limit(log_used).await {
                    score = cov::compute(&root, slug);
                    let mut r = row(pass, "stopped: usage limit", &score, &root, slug);
                    r.flag_staged = prow.flag_staged;
                    r.flag_kept = prow.flag_kept;
                    r.gear = prow.gear;
                    r.fixed = prow.fixed;
                    st.passes.push(r);
                    save_state(&shadow, slug, &st);
                    write_report(&shadow, slug, &st);
                    self.log(format!("{slug}: REPLAY stops at pass {pass}: Claude usage limit")).await;
                    break;
                }
            }

            // 5. SCORE
            score = cov::compute(&root, slug);
            cov::write_report(&root, &score);
            let mut r = row(pass, "mastery", &score, &root, slug);
            r.flag_staged = prow.flag_staged;
            r.flag_kept = prow.flag_kept;
            r.gear = prow.gear;
            r.fixed = prow.fixed;
            self.log(format!("{slug}: REPLAY {}", row_line(&r))).await;
            st.passes.push(r);
            save_state(&shadow, slug, &st);
            write_report(&shadow, slug, &st);
            let gain = score.proven_score - start;
            // Probe stage: re-probe every `probe_every` passes (new items
            // join as open; nothing leaves the surface).
            if o.probe && o.probe_every > 0 && pass % o.probe_every == 0 && !self.stop.load(std::sync::atomic::Ordering::SeqCst) {
                self.probe_rescan(sandbox, manager, kernel, slug, o, &shadow).await;
                score = cov::compute(&root, slug);
            }
            if o.gap_loop {
                let why = self.gap_pass_end(&root, slug, &shadow, pass, &score, &mut st, gap_row.take(), Some(gain), o);
                cov::write_report(&root, &self.overlay(o, &score, &st));
                save_state(&shadow, slug, &st);
                if let Some(why) = why {
                    self.log(format!("{slug}: REPLAY gap loop stops after pass {pass}: {why}")).await;
                    gap_stopped = true;
                    break;
                }
                continue;
            }
            if gain < o.min_gain {
                self.log(format!("{slug}: REPLAY: pass {pass} gained {gain:.1} points (< {}); stopping", o.min_gain)).await;
                break;
            }
        }
        if o.gap_loop {
            // A pass cut short (usage limit, stop) or the passes asked for ran out.
            let score = cov::compute(&root, slug);
            let pass = st.passes.last().map(|r| r.pass).unwrap_or(0);
            let why = if gap_stopped {
                gap_row.as_ref().or(st.gap.passes.last()).map(|r| r.stop.clone()).unwrap_or_default()
            } else if gap_row.is_some() {
                if self.stop.load(std::sync::atomic::Ordering::SeqCst) { "stopped".to_string() } else { "Claude usage limit (the gap list and tries are saved; the next run resumes)".to_string() }
            } else if self.stop.load(std::sync::atomic::Ordering::SeqCst) {
                "stopped".to_string()
            } else {
                format!("ran the {} pass(es) asked for", o.passes)
            };
            if gap_row.is_some() || st.gap.passes.last().is_none_or(|r| r.stop.is_empty()) {
                let mut r = gap_row.take().unwrap_or_else(|| st.gap.passes.pop().unwrap_or(GapPassRow { pass, ..Default::default() }));
                r.stop = why.clone();
                self.gap_pass_end(&root, slug, &shadow, r.pass, &score, &mut st, Some(r), None, o);
            }
            cov::write_report(&root, &self.overlay(o, &score, &st));
            save_state(&shadow, slug, &st);
            let (open, proven, unr, notc) = gaploop::counts(&st.gap, &score);
            self.log(format!("{slug}: REPLAY gap loop: proven {proven}, unreachable {unr}, not-cartridge {notc}, open {open} of {} items ({why})", score.total)).await;
        }
        write_report(&shadow, slug, &st);
        Ok(library(&root).into_iter().filter(|k| k.slug == slug).count())
    }

    /// The coverage with the gap loop's retire states (gap loop only).
    fn overlay(&self, o: &ReplayOpts, c: &Coverage, st: &MasteryState) -> Coverage {
        let mut c = c.clone();
        if o.gap_loop {
            cov::apply_retired(&mut c, &gaploop::retired(&st.gap));
        }
        c
    }

    /// Gap loop, before the passes: scan the surface once more in a fresh
    /// box with the nested level, and score against the saved surface plus
    /// that level (additive), kept as `<slug>.surface.gap.json`.
    async fn gap_prescan(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, slug: &str, o: &ReplayOpts, shadow: &Path) {
        use std::sync::atomic::Ordering;
        let root = manager.root().to_path_buf();
        let rep = shadow.join(REPORTS);
        let surface_name = format!("{slug}.surface.json");
        let real_file = root.join(real_lib()).join(REPORTS).join(&surface_name);
        self.phase(if o.probe { "replay: surface scan + probes" } else { "replay: surface scan (nested)" }).await;
        // Gap loop: the nested level; probe stage: the probes (each only when asked).
        self.nested_scan.store(o.gap_loop, Ordering::SeqCst);
        self.probe_on.store(o.probe, Ordering::SeqCst);
        let r = Box::pin(self.mine_one(sandbox, manager, kernel, &Job::Coverage(slug.to_string()))).await;
        self.nested_scan.store(false, Ordering::SeqCst);
        self.probe_on.store(false, Ordering::SeqCst);
        for id in sandbox.reap_orphans().await {
            self.log(format!("{slug}: ejected box {id}, which the surface scan left behind")).await;
        }
        let fresh = if r.is_ok() { cov::load_surface(&root, slug) } else { None };
        let base: Option<cov::Surface> = if o.real_surface { std::fs::read_to_string(&real_file).ok().and_then(|t| serde_json::from_str(&t).ok()) } else { None };
        let merged = match (fresh, base) {
            (Some(f), Some(mut b)) => {
                if o.gap_loop {
                    let keys: Vec<String> = b.command_help.iter().map(|x| x.0.clone()).collect();
                    let add: Vec<(String, String)> = f
                        .command_help
                        .iter()
                        .filter(|(k, _)| k.matches(' ').count() == 2 && !keys.contains(k) && k.rsplit_once(' ').is_some_and(|(p, _)| keys.iter().any(|x| x == p)))
                        .cloned()
                        .collect();
                    self.log(format!("{slug}: gap loop: scoring against the saved surface plus {} nested command(s)", add.len())).await;
                    b.command_help.extend(add);
                }
                if o.probe {
                    b.probe = f.probe;
                }
                Some(b)
            }
            (Some(f), None) if !o.real_surface => Some(f),
            (_, b) => {
                let what = if o.probe { "the probe scan" } else { "the nested surface scan" };
                self.log(format!("{slug}: gap loop: {what} didn't finish{}; scoring against the saved surface", r.as_ref().err().map(|e| format!(" ({e})")).unwrap_or_default())).await;
                b
            }
        };
        let _ = std::fs::create_dir_all(&rep);
        match merged {
            Some(m) => {
                let t = serde_json::to_string(&m).unwrap_or_default();
                let _ = std::fs::write(rep.join(&surface_name), &t);
                if o.gap_loop {
                    let _ = std::fs::write(rep.join(format!("{slug}.surface.gap.json")), &t);
                }
                if o.probe {
                    let _ = std::fs::write(rep.join(format!("{slug}.surface.probe.json")), &t);
                    self.probe_reports(&root, slug, shadow, &m).await;
                }
            }
            None => {
                if o.real_surface {
                    let _ = std::fs::copy(&real_file, rep.join(&surface_name));
                }
            }
        }
    }

    /// Probe stage: the probe report and the coverage with probe items.
    async fn probe_reports(&self, root: &Path, slug: &str, shadow: &Path, s: &cov::Surface) {
        let Some(pb) = &s.probe else {
            self.log(format!("{slug}: probe stage: no probe block (the probes didn't run in the box)")).await;
            return;
        };
        let c = cov::compute(root, slug);
        let legacy = c.total_v3.unwrap_or(c.total);
        let _ = std::fs::write(shadow.join(REPORTS).join(format!("{slug}.probe.md")), crate::sandbox::probe::report_md(slug, pb, legacy));
        cov::write_report(root, &c);
        self.log(format!(
            "{slug}: probe stage: {} strong probe item(s) ({} new to the score), {} weak candidate(s); coverage {}% (proven {}%) across {} items; v3 {}% / {}% across {}",
            pb.items.len(),
            c.total.saturating_sub(legacy),
            pb.candidates.len(),
            c.score,
            c.proven_score,
            c.total,
            c.score_v3.unwrap_or(0.0),
            c.proven_score_v3.unwrap_or(0.0),
            legacy
        ))
        .await;
    }

    /// Probe stage, every `probe_every` passes: probe again in a fresh box and
    /// merge into the scored surface (new items open; unseen ones stale).
    async fn probe_rescan(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, slug: &str, o: &ReplayOpts, shadow: &Path) {
        use std::sync::atomic::Ordering;
        let root = manager.root().to_path_buf();
        let rep = shadow.join(REPORTS);
        let surface_name = format!("{slug}.surface.json");
        let probe_file = rep.join(format!("{slug}.surface.probe.json"));
        let Some(mut cur) = std::fs::read_to_string(&probe_file).ok().and_then(|t| serde_json::from_str::<cov::Surface>(&t).ok()) else { return };
        self.phase("replay: re-probe").await;
        self.probe_on.store(true, Ordering::SeqCst);
        let r = Box::pin(self.mine_one(sandbox, manager, kernel, &Job::Coverage(slug.to_string()))).await;
        self.probe_on.store(false, Ordering::SeqCst);
        for id in sandbox.reap_orphans().await {
            self.log(format!("{slug}: ejected box {id}, which the re-probe left behind")).await;
        }
        let fresh = if r.is_ok() { cov::load_surface(&root, slug).and_then(|f| f.probe) } else { None };
        match (fresh, cur.probe.as_mut()) {
            (Some(n), Some(old)) => {
                let (added, stale) = crate::sandbox::probe::merge_reprobe(old, n);
                self.log(format!("{slug}: re-probe: {added} new probe item(s), {stale} stale (kept)")).await;
            }
            (Some(n), None) => cur.probe = Some(n),
            (None, _) => self.log(format!("{slug}: re-probe didn't finish; keeping the probe items as they were")).await,
        }
        let _ = o;
        let t = serde_json::to_string(&cur).unwrap_or_default();
        let _ = std::fs::write(rep.join(&surface_name), &t);
        let _ = std::fs::write(&probe_file, &t);
        self.probe_reports(&root, slug, shadow, &cur).await;
    }

    /// Gap loop step 0 of a pass: refresh the gap list, build the targeted
    /// veins (no model), re-prove the "both, unproven" skills (no model),
    /// and mine the veins through the v1 wet -> dry -> prove pipeline.
    /// Ok(row) to carry on with the pass; Err(row) to stop the loop.
    #[allow(clippy::too_many_arguments)]
    async fn gap_veins(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, slug: &str, o: &ReplayOpts, shadow: &Path, pass: usize, surface: &cov::Surface, score: &mut Coverage, st: &mut MasteryState, log_used: &mut usize) -> std::result::Result<GapPassRow, GapPassRow> {
        use std::sync::atomic::Ordering;
        let root = manager.root().to_path_buf();
        self.phase(&format!("replay pass {pass}: gap veins")).await;
        let sk = skill_info(&root, slug);
        let unr = run_unreachable(&root, slug, o);
        let unr_fn = |n: &str| super::super::runconfig::unreachable_in(n, &unr);
        gaploop::refresh_with(&mut st.gap, score, &sk, &unr_fn, pass, o.gap_max_tries);
        let (open, proven, unr, notc) = gaploop::counts(&st.gap, score);
        let mut row = GapPassRow { pass, open_before: open, ..Default::default() };
        if let Some(why) = gaploop::stop_reason(open, None, o.min_gain, false) {
            row.stop = why;
            return Err(row);
        }
        let mut plan = gaploop::plan(score, surface, &st.gap, &sk, o.gap_veins_per_pass);
        if !o.p2 {
            // Gap veins need the model; without P2 only the re-prove runs.
            plan.wet.clear();
            plan.dry.clear();
            plan.targeted.retain(|_, v| v == "reprove");
        }
        row.wet_veins = plan.wet.len();
        row.dry_veins = plan.dry.len();
        row.reprove = plan.reprove.len();
        row.targeted = plan.targeted.len();
        self.log(format!(
            "{slug}: REPLAY pass {pass}: gap loop: {open} open (proven {proven}, unreachable {unr}, not-cartridge {notc}); targeting {} item(s): {} wet vein(s), {} dry vein(s), {} skill(s) to re-prove",
            plan.targeted.len(),
            plan.wet.len(),
            plan.dry.len(),
            plan.reprove.len()
        ))
        .await;
        gaploop::mark_targeted(&mut st.gap, &plan, pass);
        save_state(shadow, slug, st);
        // both, unproven: SkillBridge re-proves them (no model); what fails
        // goes to this pass's FIX stage.
        let mut reprove_done = plan.reprove.is_empty();
        if !plan.reprove.is_empty() && !self.stop.load(Ordering::SeqCst) {
            self.phase(&format!("replay pass {pass}: re-proving {} gap skill(s)", plan.reprove.len())).await;
            *log_used += self.mastery_batch(sandbox, manager, kernel, slug, BatchKind::Retest, &plan.reprove, false, o.workers, "").await;
            reprove_done = true;
        }
        let mut limit = false;
        // Veins whose whole mining run finished, and veins whose wet batch ran
        // in a run cut short: both feed the tries, even when the pass ends on
        // the usage limit (tries are never skipped for veins that ran).
        let mut done: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut partial: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let intents_all = if o.intent_loop { super::intent::plan(&plan, &st.gap, o.gap_max_tries) } else { Default::default() };
        if o.intent_loop {
            self.log(format!("{slug}: REPLAY pass {pass}: intent loop: {} intent(s) planned in code (one short agent session each, up to {} turns, one replan)", intents_all.len(), o.intent_turns.max(1))).await;
        }
        let mut intent_recs: BTreeMap<String, (u32, String, String)> = BTreeMap::new();
        let mut budget_out = false;
        let runs = gaploop::chunks(&plan, o.gap_chunk);
        let n_runs = runs.len();
        for (ri, t) in runs.into_iter().enumerate() {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            if n_runs > 1 {
                self.log(format!("{slug}: REPLAY pass {pass}: gap mining run {} of {n_runs} ({} wet, {} dry vein(s))", ri + 1, t.wet.len(), t.dry.len())).await;
            }
            let paths: Vec<String> = t.wet.iter().chain(t.dry.iter()).map(|v| v.path.clone()).collect();
            if let Ok(mut g) = self.gap_ran.lock() {
                *g = Some(std::collections::BTreeSet::new());
            }
            self.gap_lean.store(o.gap_lean_prompt, Ordering::SeqCst);
            self.gap_batch.store(o.gap_batch, Ordering::SeqCst);
            if o.intent_loop {
                let plan_run: BTreeMap<String, super::intent::Intent> = t.wet.iter().filter_map(|v| intents_all.get(&v.path).map(|i| (v.path.clone(), i.clone()))).collect();
                if let Ok(mut g) = self.intents.lock() {
                    *g = Some(super::intent::IntentRun { plan: plan_run, turns: o.intent_turns.max(1), ..Default::default() });
                }
                self.intent_on.store(true, Ordering::SeqCst);
            }
            if let Ok(mut g) = self.gap_targets.lock() {
                *g = Some(t);
            }
            // The v1 path: no compiler, no lean prompt, no agent tools
            // (intent_loop: each wet vein's own short session, v1 when tools can't run).
            let go = ReplayOpts { v2: false, compile_only: false, lean: false, tools: false, wet_batches: 0, ..o.clone() };
            let (_, l) = Box::pin(self.replay_mine(sandbox, manager, kernel, slug, &go, shadow, pass, "gap veins", st)).await;
            if let Ok(mut g) = self.gap_targets.lock() {
                *g = None;
            }
            if o.intent_loop {
                self.intent_on.store(false, Ordering::SeqCst);
                let run = self.intents.lock().ok().and_then(|mut g| g.take()).unwrap_or_default();
                budget_out |= run.budget_out;
                for (p, r) in run.recs {
                    intent_recs.insert(p, (r.attempts, r.outcome, r.fail));
                }
            }
            self.gap_lean.store(false, Ordering::SeqCst);
            self.gap_batch.store(0, Ordering::SeqCst);
            let ran = self.gap_ran.lock().ok().and_then(|mut g| g.take()).unwrap_or_default();
            let cut = l || self.stop.load(Ordering::SeqCst);
            for p in paths {
                if !ran.contains(&p) {
                    continue;
                }
                if cut {
                    partial.insert(p);
                } else {
                    done.insert(p);
                }
            }
            if cut {
                limit = l;
                break;
            }
            if budget_out {
                // The ledger is at its reserve: this run's dry and prove ran;
                // the next invocation resumes from the saved gap list.
                break;
            }
        }
        *score = cov::compute(&root, slug);
        if o.intent_loop {
            let n = gaploop::count_tries_intents(&mut st.gap, score, &intent_recs);
            let failed = intent_recs.values().filter(|r| r.1 == "fail").count();
            let passed = intent_recs.values().filter(|r| r.1 == "pass").count();
            self.log(format!("{slug}: REPLAY pass {pass}: intent loop: {} intent(s) ran ({passed} passed, {failed} out of attempts), tries counted for {n} item(s); {}", intent_recs.len(), self.ledger_summary())).await;
        }
        if budget_out && !self.stop.load(Ordering::SeqCst) && !limit {
            gaploop::count_tries_ran(&mut st.gap, score, &done, &partial, reprove_done);
            row.stop = "intent budget at its reserve (dry and prove ran; the gap list and tries are saved; the next run resumes)".into();
            save_state(shadow, slug, st);
            return Err(row);
        }
        let usage = limit || self.hit_usage_limit(*log_used).await;
        if usage || self.stop.load(Ordering::SeqCst) {
            // Tries for what really ran are kept; veins that never ran are planned again.
            gaploop::count_tries_ran(&mut st.gap, score, &done, &partial, reprove_done);
            row.stop = if self.stop.load(Ordering::SeqCst) { "stopped".into() } else { gaploop::stop_reason(1, None, 0.0, true).unwrap_or_default() };
            save_state(shadow, slug, st);
            return Err(row);
        }
        gaploop::count_tries_ran(&mut st.gap, score, &done, &partial, reprove_done);
        save_state(shadow, slug, st);
        Ok(row)
    }

    /// Gap loop, end of a pass: retire, count, report; returns why to stop.
    #[allow(clippy::too_many_arguments)]
    fn gap_pass_end(&self, root: &Path, slug: &str, shadow: &Path, pass: usize, score: &Coverage, st: &mut MasteryState, row: Option<GapPassRow>, gain: Option<f64>, o: &ReplayOpts) -> Option<String> {
        let min_gain = o.min_gain;
        let sk = skill_info(root, slug);
        let unr = run_unreachable(root, slug, o);
        let unr_fn = |n: &str| super::super::runconfig::unreachable_in(n, &unr);
        gaploop::refresh_with(&mut st.gap, score, &sk, &unr_fn, pass, o.gap_max_tries);
        let (open, proven, unr, notc) = gaploop::counts(&st.gap, score);
        let mut r = row.unwrap_or(GapPassRow { pass, ..Default::default() });
        (r.open_after, r.proven_after, r.unreachable_after, r.not_cartridge_after) = (open, proven, unr, notc);
        let why = if r.stop.is_empty() { gaploop::stop_reason(open, gain, min_gain, false) } else { Some(r.stop.clone()) };
        r.stop = why.clone().unwrap_or_default();
        st.gap.passes.push(r);
        let _ = std::fs::create_dir_all(shadow.join(REPORTS));
        let _ = std::fs::write(shadow.join(REPORTS).join(format!("{slug}.gap-loop.md")), gaploop::report_md(slug, &st.gap, score));
        let _ = std::fs::write(shadow.join(REPORTS).join(format!("{slug}.gap-loop.json")), serde_json::to_string_pretty(&st.gap).unwrap_or_default());
        why
    }

    /// TEMPORARY: the shared-flag sweep (REPLAY `shared_flag_sweep`; remove
    /// once mining is tuned). No model: for each
    /// open flag that most of a program's commands take, a skill that already
    /// passes and calls that command gets its own call replayed with the flag
    /// (scripts/sweep.sh) and goes back to SkillBridge's verify run, which
    /// alone keeps it (pass) or not. Failing replays are dropped rung by rung;
    /// a skill that can't keep any is restored as it was and re-proved.
    /// Returns the log lines its batches wrote.
    #[allow(clippy::too_many_arguments)]
    async fn sweep_stage(&self, sandbox: &Arc<SandboxManager>, manager: &WorkspaceManager, kernel: &Arc<Kernel>, slug: &str, o: &ReplayOpts, shadow: &Path, surface: &cov::Surface, score: &Coverage, st: &mut MasteryState) -> usize {
        use std::sync::atomic::Ordering;
        let root = manager.root().to_path_buf();
        self.phase("replay: shared-flag sweep").await;
        let shared = sweep::shared_flags(surface, o.shared_flag_share);
        let n_shared: usize = shared.values().map(|v| v.len()).sum();
        if n_shared == 0 {
            self.log(format!("{slug}: REPLAY shared-flag sweep: no flag is shared by {:.0}% of a program's commands", o.shared_flag_share * 100.0)).await;
            return 0;
        }
        let help_of: HashMap<&str, &str> = surface.command_help.iter().map(|(k, h)| (k.as_str(), h.as_str())).collect();
        let lib = shadow.join(SKILLS);
        let before = shadow.join(sweep::BEFORE_DIR);
        // Before-copies are this sweep's own: none left from an earlier run.
        let _ = std::fs::remove_dir_all(&before);
        let skills: Vec<super::MinedSkill> = library(&root).into_iter().filter(|k| k.slug == slug).collect();
        let status: HashMap<&str, &str> = skills.iter().map(|k| (k.name.as_str(), k.status.as_str())).collect();
        let retired = gaploop::retired(&st.gap);
        // (command, dry) -> the replays its open shared flags need on that side.
        let mut need: BTreeMap<(String, bool), Vec<String>> = BTreeMap::new();
        for i in score.items.iter().filter(|i| i.kind == "flag" && !i.proven) {
            if retired.contains_key(&gaploop::key(i)) {
                continue;
            }
            let Some(p) = i.id.rfind(" --") else { continue };
            let (cmd, flag) = (&i.id[..p], &i.id[p + 1..]);
            let Some((bin, _)) = cmd.split_once(' ') else { continue };
            if !shared.get(bin).is_some_and(|f| f.contains(flag)) {
                continue;
            }
            let Some(spec) = sweep::spec_for(help_of.get(cmd).copied().unwrap_or(""), flag) else { continue };
            for dry in [false, true] {
                let side = if dry { &i.dry } else { &i.wet };
                if side.iter().any(|n| status.get(n.as_str()).is_some_and(|s| *s == "pass" || *s == "shipped")) {
                    continue;
                }
                if st.sweep.failed.contains(&format!("{}:{cmd} {flag}", if dry { "dry" } else { "wet" })) {
                    continue;
                }
                need.entry((cmd.to_string(), dry)).or_default().push(spec.clone());
            }
        }
        let text_of = |n: &str| -> String {
            let s = lib.join(n).join("scripts");
            format!("{}\n{}", std::fs::read_to_string(s.join("verify.sh")).unwrap_or_default(), std::fs::read_to_string(s.join("run.sh")).unwrap_or_default())
        };
        // A skill with no recorded verify time is taken as a 20 s one.
        let ms_of = |n: &str| -> u64 { std::fs::read_to_string(lib.join(n).join("assets").join(super::VERIFY_MS_FILE)).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(20_000) };
        let mut taken: HashSet<String> = st.sweep.skills.iter().filter(|(_, r)| r.state != "untested").map(|(n, _)| n.clone()).collect();
        let mut staged: Vec<String> = vec![];
        let n_need: usize = need.values().map(|v| v.len()).sum();
        for ((cmd, dry), mut specs) in need {
            if staged.len() >= sweep::PER_PASS || self.stop.load(Ordering::SeqCst) {
                break;
            }
            specs.sort();
            specs.dedup();
            let Some((bin, rest)) = cmd.split_once(' ') else { continue };
            let help = help_of.get(cmd.as_str()).copied().unwrap_or("");
            let mut cands: Vec<&super::MinedSkill> = skills
                .iter()
                .filter(|k| (k.kind == "dry") == dry && k.status == "pass" && !taken.contains(&k.name))
                .filter(|k| {
                    let sc = lib.join(&k.name).join("scripts");
                    !sc.join(sweep::SWEEP_SH).exists() && std::fs::read_to_string(sc.join("verify.sh")).is_ok_and(|v| v.contains("set -euo pipefail\n"))
                })
                .filter(|k| calls_cmd(&text_of(&k.name), bin, rest))
                .collect();
            cands.sort_by_key(|k| (ms_of(&k.name), k.name.clone()));
            for k in cands {
                if specs.is_empty() || staged.len() >= sweep::PER_PASS {
                    break;
                }
                let ms = ms_of(&k.name);
                let r = sweep::replays_for(ms);
                if r == 0 {
                    continue;
                }
                let take: Vec<String> = specs.drain(..r.min(specs.len())).collect();
                let rec = SweepRec { cmd: cmd.clone(), side: if dry { "dry".into() } else { "wet".into() }, specs: take, rung: 0, state: "staged".into() };
                if self.sweep_stage_skill(&lib, &before, &k.name, &rec, help, ms) {
                    st.sweep.skills.insert(k.name.clone(), rec);
                    taken.insert(k.name.clone());
                    staged.push(k.name.clone());
                } else {
                    specs.extend(rec.specs);
                }
            }
        }
        save_state(shadow, slug, st);
        self.log(format!("{slug}: REPLAY shared-flag sweep (TEMPORARY): {n_shared} shared flag(s); {n_need} open side(s) a replay can try; staged {} passing skill(s)", staged.len())).await;
        let mut log_used = 0usize;
        let mut round = staged.clone();
        let mut restored: HashSet<String> = HashSet::new();
        let mut kept = 0usize;
        for _rung in 0..=sweep::MAX_RUNGS {
            if round.is_empty() || self.stop.load(Ordering::SeqCst) {
                break;
            }
            self.phase(&format!("replay: shared-flag sweep: re-proving {} skill(s)", round.len())).await;
            log_used += self.mastery_batch(sandbox, manager, kernel, slug, BatchKind::Retest, &round, false, o.workers, "").await;
            let mut next = vec![];
            for n in &round {
                if restored.contains(n) {
                    continue;
                }
                let Some(mut rec) = st.sweep.skills.get(n).cloned() else { continue };
                let md = std::fs::read_to_string(lib.join(n).join("SKILL.md")).unwrap_or_default();
                let status = status_of(&parse_front(&md));
                let vlog = std::fs::read_to_string(lib.join(n).join("assets").join("verify.log")).unwrap_or_default();
                if vlog.is_empty() {
                    // Not re-tested (stopped): put it back as it was; retried next pass.
                    self.restore_before(&lib, &before, n);
                    rec.state = "untested".into();
                    st.sweep.skills.insert(n.clone(), rec);
                    continue;
                }
                if status == "pass" && vlog.contains(&sweep::ok_line(&rec.cmd)) {
                    rec.state = "kept".into();
                    kept += 1;
                    st.sweep.skills.insert(n.clone(), rec);
                    continue;
                }
                let failed = sweep::failed_specs(&vlog);
                for f in &failed {
                    st.sweep.failed.insert(format!("{}:{} {}", rec.side, rec.cmd, sweep::flag_of(f)));
                }
                let mut rest: Vec<String> = rec.specs.iter().filter(|x| !failed.contains(x)).cloned().collect();
                let no_call = vlog.contains("sweep: no recorded") || vlog.contains("sweep: the recorded");
                if failed.is_empty() {
                    // It failed for another reason (time, say): fewer replays.
                    if no_call || rest.len() <= 1 {
                        rest.clear();
                    } else {
                        rest.truncate(rest.len() / 2);
                    }
                }
                rec.rung += 1;
                let help = help_of.get(rec.cmd.as_str()).copied().unwrap_or("");
                let ms = std::fs::read_to_string(before.join(n).join("assets").join(super::VERIFY_MS_FILE)).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(20_000);
                rec.specs = rest;
                if rec.specs.is_empty() || rec.rung > sweep::MAX_RUNGS || !self.sweep_stage_skill(&lib, &before, n, &rec, help, ms) {
                    // Give up on this skill: put it back as it was and re-prove
                    // it, so its status is a fresh run of the old scripts.
                    self.restore_before(&lib, &before, n);
                    rec.state = "given-up".into();
                    restored.insert(n.clone());
                }
                st.sweep.skills.insert(n.clone(), rec);
                next.push(n.clone());
            }
            round = next;
            save_state(shadow, slug, st);
        }
        let last: Vec<String> = round.into_iter().filter(|n| restored.contains(n)).collect();
        if !last.is_empty() && !self.stop.load(Ordering::SeqCst) {
            log_used += self.mastery_batch(sandbox, manager, kernel, slug, BatchKind::Retest, &last, false, o.workers, "").await;
        }
        save_state(shadow, slug, st);
        self.log(format!("{slug}: REPLAY shared-flag sweep (TEMPORARY): kept {kept} of {} staged skill(s); {} flag side(s) left to the gap veins", staged.len(), st.sweep.failed.len())).await;
        log_used
    }

    /// TEMPORARY sweep: stage one skill from its before-copy with these replays.
    fn sweep_stage_skill(&self, lib: &Path, before: &Path, name: &str, rec: &SweepRec, help: &str, verify_ms: u64) -> bool {
        let Some((bin, _)) = rec.cmd.split_once(' ') else { return false };
        let src = before.join(name);
        if !src.join("SKILL.md").is_file() {
            // Never take a copy the sweep already staged as "before".
            if lib.join(name).join("scripts").join(sweep::SWEEP_SH).exists() {
                return false;
            }
            let _ = std::fs::remove_dir_all(&src);
            if copy_tree(&lib.join(name), &src).is_err() {
                return false;
            }
        }
        let Some(v) = std::fs::read_to_string(src.join("scripts").join("verify.sh")).ok().and_then(|v| sweep::wrap_verify(&v, bin, &rec.cmd)) else { return false };
        let Ok(md) = std::fs::read_to_string(src.join("SKILL.md")) else { return false };
        let dst = lib.join(name);
        let _ = std::fs::remove_dir_all(&dst);
        if copy_tree(&src, &dst).is_err() {
            return false;
        }
        // Its last run was of the old scripts: the re-test makes a new one.
        let _ = std::fs::remove_file(dst.join("assets").join("verify.log"));
        let _ = std::fs::write(dst.join("scripts").join(sweep::SWEEP_SH), sweep::sweep_sh(bin, &rec.specs, verify_ms));
        let _ = std::fs::write(dst.join("scripts").join("verify.sh"), v);
        let mut body = md.trim_end_matches('\n').to_string() + "\n";
        if body.matches("```").count() % 2 == 1 {
            body.push_str("```\n");
        }
        body.push_str(&sweep::section(&usage_of(help, &rec.cmd), &rec.specs));
        let _ = std::fs::write(dst.join("SKILL.md"), body);
        true
    }

    /// Write scripts/flags.sh at this rung, from the skill as it was before
    /// the flag stage first touched it. False when it can't be staged.
    #[allow(clippy::too_many_arguments)]
    fn stage_flags(&self, lib: &Path, before: &Path, name: &str, cmd_id: &str, help: &str, level: u8, prof: &FlagProfile, env_keep: &[String]) -> bool {
        let Some((bin, cmd)) = cmd_id.split_once(' ') else { return false };
        let src = before.join(name);
        if !src.join("SKILL.md").is_file() {
            // Never take a copy the flag stage already staged as "before"
            // (its wrap would be wrapped again).
            if lib.join(name).join("scripts").join("flags.sh").exists() {
                return false;
            }
            let _ = std::fs::remove_dir_all(&src);
            if copy_tree(&lib.join(name), &src).is_err() {
                return false;
            }
        }
        let offered = parts_for(help, prof);
        let all_specs = specs_for(help, prof);
        let (parts, use_specs) = parts_at(level, &offered, !all_specs.is_empty(), prof);
        if parts.is_empty() {
            return false;
        }
        let specs: Vec<(String, String, String)> = if use_specs { all_specs } else { vec![] };
        let Some(v) = std::fs::read_to_string(src.join("scripts").join("verify.sh")).ok().and_then(|v| wrap_verify(&v, cmd, bin)) else { return false };
        let Ok(md) = std::fs::read_to_string(src.join("SKILL.md")) else { return false };
        let dst = lib.join(name);
        let _ = std::fs::remove_dir_all(&dst);
        if copy_tree(&src, &dst).is_err() {
            return false;
        }
        // Its last run was of the old scripts: the re-test makes a new one.
        let _ = std::fs::remove_file(dst.join("assets").join("verify.log"));
        let _ = std::fs::write(dst.join("scripts").join("flags.sh"), flags_sh(bin, &parts, &specs, prof, env_keep));
        let _ = std::fs::write(dst.join("scripts").join("verify.sh"), v);
        let mut body = md.trim_end_matches('\n').to_string() + "\n";
        if body.matches("```").count() % 2 == 1 {
            body.push_str("```\n");
        }
        body.push_str(&section(cmd_id, help, &parts, &specs, prof));
        let _ = std::fs::write(dst.join("SKILL.md"), body);
        true
    }

    fn restore_before(&self, lib: &Path, before: &Path, name: &str) {
        let src = before.join(name);
        if src.join("SKILL.md").is_file() {
            let dst = lib.join(name);
            let _ = std::fs::remove_dir_all(&dst);
            let _ = copy_tree(&src, &dst);
        }
    }
}


/// One A/B row for a REPLAY mining run: written to
/// `<shadow>/reports/<slug>.ab-<ms>.json` and appended to
/// `<workspaces>/.dos/v2/ab.jsonl`. Returns a one-line summary.
pub(super) fn ab_report(root: &Path, shadow: &Path, slug: &str, o: &ReplayOpts, label: &str, a: &super::AbStats, run_ms: u64) -> String {
    let skills: Vec<super::MinedSkill> = library(root).into_iter().filter(|k| k.slug == slug).collect();
    let skills_dir = shadow.join(SKILLS);
    let with_verify: Vec<&super::MinedSkill> = skills.iter().filter(|k| skills_dir.join(&k.name).join("scripts").join("verify.sh").is_file()).collect();
    let passed = with_verify.iter().filter(|k| k.status == "pass").count();
    let veins = a.veins.max(1) as f64;
    let all_in = a.usage.all_input();
    // Window cost: cache reads weighed at 10% (and 100% for the worst case).
    let weighted10 = a.usage.input as f64 + a.usage.cache_create as f64 + 0.1 * a.usage.cache_read as f64;
    let mode = match (o.tools, o.lean) {
        (true, true) => "tools+lean",
        (true, false) => "tools",
        (false, true) => "lean",
        (false, false) => "v1",
    };
    let row = serde_json::json!({
        "at_ms": crate::cartridge::now_ms(),
        "slug": slug,
        "lib": lib_dir(),
        "label": label,
        "mode": mode,
        "v2": o.v2,
        "wet_batches_cap": o.wet_batches,
        "wet_batches": a.wet_batches,
        "veins": a.veins,
        "steps": a.steps,
        "claude_processes": a.claude_processes,
        "sessions": a.sessions,
        "tools_failed": a.tools_failed,
        "turns": a.turns,
        "input_tokens": a.usage.input,
        "cache_create_tokens": a.usage.cache_create,
        "cache_read_tokens": a.usage.cache_read,
        "output_tokens": a.usage.output,
        "input_tokens_per_vein_all": all_in as f64 / veins,
        "input_tokens_per_vein_weighted10": weighted10 / veins,
        "skills_new": a.skills_new,
        "skills_per_vein": a.skills_new as f64 / veins,
        "skills_with_verify": with_verify.len(),
        "skills_pass": passed,
        "proven_rate": if with_verify.is_empty() { 0.0 } else { passed as f64 / with_verify.len() as f64 },
        "wet_ms": a.ms,
        "run_ms": run_ms,
        "veins_per_hour": if a.ms == 0 { 0.0 } else { a.veins as f64 * 3_600_000.0 / a.ms as f64 },
    });
    let _ = std::fs::create_dir_all(shadow.join(REPORTS));
    let _ = std::fs::write(shadow.join(REPORTS).join(format!("{slug}.ab-{}.json", crate::cartridge::now_ms())), serde_json::to_string_pretty(&row).unwrap_or_default());
    let d = root.join(".dos").join("v2");
    let _ = std::fs::create_dir_all(&d);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(d.join("ab.jsonl")) {
        use std::io::Write;
        let _ = writeln!(f, "{row}");
    }
    format!(
        "{mode}: {} veins in {} wet batch(es), {} claude process(es), {} input tokens/vein (all), {:.0} (cache reads at 10%), {:.2} skills/vein, proven {}/{}",
        a.veins,
        a.wet_batches,
        a.claude_processes,
        all_in / a.veins.max(1) as u64,
        weighted10 / veins,
        a.skills_new as f64 / veins,
        passed,
        with_verify.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;





    #[test]
    fn verify_is_wrapped_before_a_final_exit() {
        let v = "#!/usr/bin/env bash\nset -euo pipefail\nrea scan x\necho ok\nexit 0\n";
        let w = wrap_verify(v, "scan", "rea").unwrap();
        assert!(w.contains("export PATH=\"$FLAGS_DIR:$PATH\"\nrea scan x"));
        assert!(w.ends_with("bash \"$FLAGS_SH\" scan \"$FLAGS_DIR\"\nrm -rf \"$FLAGS_DIR\"\nexit 0\n"));
        assert!(wrap_verify("#!/bin/sh\necho\n", "scan", "rea").is_none());
        let v2 = "#!/usr/bin/env bash\nset -euo pipefail\nREA=${REA:-\"node /cartridge/scripts/rea.mjs\"}\n$REA scan x\n";
        assert!(wrap_verify(v2, "scan", "rea").unwrap().contains("export PATH=\"$FLAGS_DIR:$PATH\"\nexport REA=rea\nREA=${REA:-"));
        assert!(calls_cmd(v2, "rea", "scan") && !calls_cmd(v2, "rea", "sc") && calls_cmd("rea scan --json", "rea", "scan"));
    }

    #[test]
    fn gear_is_matched_and_unreachable_needs_are_not() {
        let d = std::env::temp_dir().join(format!("dos-gear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("shared")).unwrap();
        std::fs::create_dir_all(d.join("ghidra")).unwrap();
        std::fs::create_dir_all(d.join("jdk")).unwrap();
        std::fs::write(d.join("shared/gear.sh"), "    case \"$g\" in\n      tshark|gdb|binutils)\n      yara) x ;;\n").unwrap();
        let g = gear_tools(&d);
        for t in ["ghidra", "jdk", "java", "tshark", "gdb", "binutils", "objdump", "yara"] {
            assert!(g.contains(&t.to_string()), "{t}");
        }
        let unr = super::super::super::runconfig::unreachable_words(&Default::default(), &[], &[]);
        assert_eq!(gear_match_in("tshark (Wireshark CLI) on PATH", &g, &unr), vec!["tshark".to_string()]);
        assert!(gear_match_in("an Android device over adb and tshark", &g, &unr).is_empty());
        assert!(gear_match_in("a macOS host with Xcode", &g, &unr).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bench_names_are_checked() {
        assert!(valid_bench_name(".skill-library-bench"));
        assert!(!valid_bench_name(".skill-library"));
        assert!(!valid_bench_name(".skill-library-"));
        assert!(!valid_bench_name(".skill-library-../x"));
    }

    #[tokio::test]
    async fn library_paths_follow_the_bench_scope() {
        assert_eq!(lib_dir(), LIBRARY_DIR);
        let inner = super::super::BENCH_LIB.scope(".skill-library-bench".to_string(), async { (lib_dir(), super::super::in_bench()) }).await;
        assert_eq!(inner, (".skill-library-bench".to_string(), true));
        assert!(!super::super::in_bench());
    }

    #[test]
    fn gap_loop_is_off_by_default_and_old_callers_are_unchanged() {
        let d = ReplayOpts::default();
        assert!(!d.gap_loop && !d.seed_from_real);
        assert_eq!(d.gap_veins_per_pass, 40);
        // A saved/older ReplayOpts JSON without the new keys loads with them off.
        let mut j = serde_json::to_value(&d).unwrap();
        for k in ["gap_loop", "gap_veins_per_pass", "seed_from_real"] {
            j.as_object_mut().unwrap().remove(k);
        }
        let back: ReplayOpts = serde_json::from_value(j).unwrap();
        assert!(!back.gap_loop && !back.seed_from_real && back.gap_veins_per_pass == 40);
        // The Miner has no targets and no nested scan unless the gap loop sets them.
        let m = Miner::default();
        assert!(m.gap_targets.lock().unwrap().is_none());
        assert!(!m.nested_scan.load(std::sync::atomic::Ordering::SeqCst));
        // A mastery state that never ran the gap loop serializes as before.
        let st = MasteryState::default();
        assert!(!serde_json::to_string(&st).unwrap().contains("gap"));
        let old: MasteryState = serde_json::from_str(r#"{"level":{},"cmd":{},"gear_tried":[],"fix_tried":[],"passes":[]}"#).unwrap();
        assert!(old.gap.is_empty());
        // The dry prompt of a normal dry vein is unchanged (no gap line); a gap
        // dry vein adds the items to cover.
        let dir = std::env::temp_dir().join(format!("dos-gapdry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scan-w")).unwrap();
        std::fs::write(dir.join("scan-w/SKILL.md"), "---\nname: scan-w\n---\nrea scan --x\n").unwrap();
        let mut wet = std::collections::HashMap::new();
        wet.insert("scan-w".to_string(), dir.join("scan-w"));
        let g = super::super::Grounder::new(wet, String::new(), vec![], dir.clone());
        let normal = super::super::Vein { kind: "wet".into(), path: "wet:scan-w".into(), title: "Use when".into() };
        let gap = super::super::Vein { kind: gaploop::GAP_DRY_KIND.into(), path: "wet:scan-w".into(), title: "`rea scan --x`".into() };
        let a = super::super::dry_prompt(&g, &[&normal], &[], 1, 1);
        let b = super::super::dry_prompt(&g, &[&gap], &[], 1, 1);
        assert!(!a.contains("coverage check"));
        assert_eq!(b.replace("SkillBridge's coverage check: no dry skill covers these from `scan-w` yet; cover each one: `rea scan --x`\n\n", ""), a);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backend_is_claude_by_default_and_serializes_as_before() {
        let d = ReplayOpts::default();
        assert!(d.openrouter.is_none());
        let j = serde_json::to_value(&d).unwrap();
        assert!(j.get("openrouter").is_none(), "no new key when the backend is Claude");
        let back: ReplayOpts = serde_json::from_value(j.clone()).unwrap();
        assert!(back.openrouter.is_none());
        let mut k = j;
        k["openrouter"] = serde_json::json!({ "model": "anthropic/claude-sonnet-5.5" });
        let or: ReplayOpts = serde_json::from_value(k).unwrap();
        let c = or.openrouter.unwrap();
        assert_eq!((c.cap_usd, c.max_tokens), (None, crate::sandbox::openrouter::DEFAULT_MAX_TOKENS));
        assert_eq!(crate::sandbox::taskroute::strong_breaker(), crate::sandbox::taskroute::STRONG);
    }

    #[test]
    fn fix_options_are_off_by_default_and_the_default_output_is_byte_identical() {
        // Every new REPLAY option is off (or its old value) by default.
        let d = ReplayOpts::default();
        assert!(!d.shared_flag_sweep && !d.gap_lean_prompt && !d.bad_reply_nudge && !d.gap_backfill);
        assert_eq!((d.gap_chunk, d.gap_max_tries, d.gap_batch), (0, gaploop::MAX_TRIES, 0));
        assert_eq!(d.shared_flag_share, sweep::DEFAULT_SHARE);
        // An older ReplayOpts JSON without the new keys loads with them off.
        let mut j = serde_json::to_value(&d).unwrap();
        for k in ["shared_flag_sweep", "shared_flag_share", "gap_chunk", "gap_max_tries", "gap_lean_prompt", "bad_reply_nudge", "gap_batch", "gap_backfill"] {
            assert!(j.as_object_mut().unwrap().remove(k).is_some(), "{k}");
        }
        let back: ReplayOpts = serde_json::from_value(j).unwrap();
        assert!(!back.shared_flag_sweep && !back.gap_lean_prompt && !back.bad_reply_nudge && back.gap_chunk == 0 && back.gap_max_tries == 2);
        // A state that never swept serializes byte for byte as before (no new key).
        let st = MasteryState::default();
        let js = serde_json::to_string(&st).unwrap();
        assert_eq!(js, r#"{"level":{},"cmd":{},"gear_tried":[],"fix_tried":[],"passes":[],"mine_runs":0,"last_mine_new":null}"#);
        assert!(serde_json::from_str::<MasteryState>(&js).unwrap().sweep.is_empty());
        // The Miner's new switches are off; no gap run is being tracked.
        let m = Miner::default();
        assert!(!m.gap_lean.load(std::sync::atomic::Ordering::SeqCst) && !m.bad_reply_nudge.load(std::sync::atomic::Ordering::SeqCst));
        assert!(m.gap_ran.lock().unwrap().is_none());
        assert_eq!(m.gap_batch.load(std::sync::atomic::Ordering::SeqCst), 0);
        // Outside a gap run, nothing is recorded as ran.
        m.gap_mark_ran(&["x".to_string()], &[]);
        assert!(m.gap_ran.lock().unwrap().is_none());
        // tag_new (dry renames, wet never) and the reply writer are unchanged with the options off.
        let out = std::env::temp_dir().join(format!("dos-fixdef-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        for n in ["taken-wet", "taken-dry"] {
            std::fs::create_dir_all(out.join(n)).unwrap();
            std::fs::write(out.join(n).join("SKILL.md"), format!("---\nname: {n}\ndescription: d\n---\nb\n")).unwrap();
        }
        let taken = vec!["taken-wet".to_string(), "taken-dry".to_string()];
        assert_eq!(super::super::tag_new(&out, &["taken-wet".to_string()], "wet", &taken), vec!["taken-wet".to_string()]);
        assert_eq!(super::super::tag_new(&out, &["taken-dry".to_string()], "dry", &taken), vec!["taken-dry-use".to_string()]);
        let reply = "=== FILE: taken-wet/SKILL.md ===\n---\nname: taken-wet\ndescription: d\n---\nb\n=== END FILE ===\n";
        assert_eq!(super::super::rename_taken(reply, &[], &out), reply);
        let renamed = super::super::rename_taken(reply, &taken, &out);
        assert!(renamed.contains("=== FILE: taken-wet-use/SKILL.md") && renamed.contains("\nname: taken-wet-use\n"));
        let _ = std::fs::remove_dir_all(&out);
        // A bad (unparsed) reply is recognised; a normal say is not.
        assert!(super::super::bad_reply("{\"say\":\"x\",\"run\":\"cat > a <<EOF") && super::super::bad_reply("```json\n{"));
        assert!(!super::super::bad_reply("Batch 2: reading the help"));
    }

    #[test]
    fn the_sweep_never_writes_a_status_and_names_no_cartridge() {
        // The sweep stage only stages scripts; SkillBridge's verify run (Retest) sets status.
        let src = include_str!("sweep.rs");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        for bad in ["skillbridge-verified", "skillbridge-proof", "set_meta", "std::fs::write", "remove_dir"] {
            assert!(!code.contains(bad), "sweep.rs contains {bad}");
        }
        let me = include_str!("mastery.rs");
        let a = me.find("async fn sweep_stage").unwrap();
        let b = me.find("/// Write scripts/flags.sh at this rung").unwrap();
        let stage = &me[a..b];
        assert!(!stage.contains("skillbridge-verified") && !stage.contains("set_meta"));
        assert!(stage.contains("BatchKind::Retest"));
        // Universal: no program, cartridge or flag is named in the sweep's code or template.
        let tpl = include_str!("sweep.tpl.sh");
        for t in [code, stage, tpl] {
            let low = t.to_lowercase();
            for bad in ["rea ", "\"rea", "rea_", "artex", "ghidra", "--token", "--llms", "--schema", "--columns", "--filter-output", "--full-output", "--no-retain", "--timings"] {
                assert!(!low.contains(bad), "the sweep names {bad}");
            }
        }
    }

    #[test]
    fn probe_is_off_by_default_and_unreachable_ignore_is_per_run() {
        let d = ReplayOpts::default();
        assert!(!d.probe && !d.proven_scripts && d.unreachable_ignore.is_empty() && d.probe_every == 2);
        let mut j = serde_json::to_value(&d).unwrap();
        for k in ["probe", "probe_every", "unreachable_ignore", "proven_scripts"] {
            j.as_object_mut().unwrap().remove(k);
        }
        let back: ReplayOpts = serde_json::from_value(j).unwrap();
        assert!(!back.probe && !back.proven_scripts && back.unreachable_ignore.is_empty() && back.probe_every == 2);
        let m = Miner::default();
        assert!(!m.probe_on.load(std::sync::atomic::Ordering::SeqCst) && !m.proven_scripts.load(std::sync::atomic::Ordering::SeqCst));
        // unreachable_ignore drops only the named words, for this run only
        use super::super::super::runconfig::{unreachable_in, unreachable_words, RunConfig};
        let cfg = RunConfig { unreachable: vec!["go binary".into()], ..Default::default() };
        let note = "needs a go binary built for the box";
        let all = unreachable_words(&cfg, &[], &[]);
        let ign = unreachable_words(&cfg, &["go binary".to_string()], &[]);
        assert!(unreachable_in(note, &all));
        assert!(!unreachable_in(note, &ign));
        assert!(unreachable_in("needs network access", &ign));
        assert!(gear_match_in("needs a go binary and ghidra", &["ghidra".to_string()], &ign) == vec!["ghidra".to_string()]);
        assert!(gear_match_in("needs a go binary and ghidra", &["ghidra".to_string()], &all).is_empty());
        assert!(unreachable_in(note, &unreachable_words(&cfg, &[], &[])), "the run config's list is unchanged");
    }

    #[test]
    fn scripts_byproduct_only_on_pass_with_run_sh_byte_for_byte() {
        let d = tempfile::tempdir().unwrap();
        let sk = d.path().join("start-srv");
        std::fs::create_dir_all(sk.join("scripts")).unwrap();
        std::fs::create_dir_all(sk.join("assets")).unwrap();
        let md = "---\nname: start-srv\nskillbridge-verified: pass\nskillbridge-proof: x\n---\nbody\n";
        std::fs::write(sk.join("SKILL.md"), md).unwrap();
        let run = "#!/usr/bin/env bash\nset -e\nsrv -addr 127.0.0.1:1 > \"$OUT_DIR/x\"\n";
        std::fs::write(sk.join("scripts/run.sh"), run).unwrap();
        std::fs::write(sk.join("scripts/verify.sh"), "bash scripts/run.sh\n").unwrap();
        std::fs::write(sk.join("assets/verify.log"), "ok\n").unwrap();
        // pass: written, body == run.sh, valid header; SKILL.md untouched
        assert!(super::super::write_byproduct(&sk, "start-srv", "demo", "pass", &[]).unwrap().contains("froze"));
        let f = std::fs::read_to_string(sk.join("scripts/start-srv.sh")).unwrap();
        assert_eq!(crate::sandbox::probe::byproduct_body(&f).as_deref(), Some(run));
        assert!(crate::sandbox::probe::byproduct_valid(&f));
        assert_eq!(std::fs::read_to_string(sk.join("SKILL.md")).unwrap(), md);
        // fail: the stale frozen script goes
        assert!(super::super::write_byproduct(&sk, "start-srv", "demo", "fail", &[]).is_some());
        assert!(!sk.join("scripts/start-srv.sh").exists());
        assert!(super::super::write_byproduct(&sk, "start-srv", "demo", "untested", &[]).is_none());
        // a secret or a host path: withheld, no file
        std::fs::write(sk.join("scripts/run.sh"), "#!/bin/bash\nsrv --token=abcdef12345\n").unwrap();
        assert!(super::super::write_byproduct(&sk, "start-srv", "demo", "pass", &[]).unwrap().contains("withheld"));
        assert!(!sk.join("scripts/start-srv.sh").exists());
        std::fs::write(sk.join("scripts/run.sh"), "#!/bin/bash\ncat /root/x\n").unwrap();
        assert!(super::super::write_byproduct(&sk, "start-srv", "demo", "pass", &[]).unwrap().contains("host path"));
        std::fs::write(sk.join("scripts/run.sh"), "#!/bin/bash\nsrv -k hunter2hunter2\n").unwrap();
        assert!(super::super::write_byproduct(&sk, "start-srv", "demo", "pass", &["hunter2hunter2".into()]).unwrap().contains("withheld"));
        // a planted file under the name (no valid header) is removed before a verify...
        std::fs::write(sk.join("scripts/run.sh"), run).unwrap();
        std::fs::write(sk.join("scripts/start-srv.sh"), "#!/bin/bash\necho planted\n").unwrap();
        assert!(super::super::remove_planted_byproduct(&sk, "start-srv").is_some());
        assert!(!sk.join("scripts/start-srv.sh").exists());
        // ...unless the skill's own scripts use it (then nothing is frozen over it)
        std::fs::write(sk.join("scripts/start-srv.sh"), "#!/bin/bash\necho helper\n").unwrap();
        std::fs::write(sk.join("scripts/verify.sh"), "bash scripts/run.sh && bash scripts/start-srv.sh\n").unwrap();
        assert!(super::super::remove_planted_byproduct(&sk, "start-srv").is_none());
        assert!(super::super::write_byproduct(&sk, "start-srv", "demo", "pass", &[]).unwrap().contains("own file"));
        assert_eq!(std::fs::read_to_string(sk.join("scripts/start-srv.sh")).unwrap(), "#!/bin/bash\necho helper\n");
        // skills named run / verify
        assert_eq!(crate::sandbox::probe::byproduct_name("run", run).as_deref(), Some("run-proven.sh"));
    }

    #[test]
    fn probes_never_write_skills_or_status() {
        // The probe module is pure: it builds box scripts and parses their
        // text; it has no file writes and never names a status key.
        let src = include_str!("probe.rs");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        for bad in ["std::fs::write", "fs::create_dir", "remove_file", "remove_dir", "skillbridge-verified", "skillbridge-proof", "set_meta", "SKILL.md"] {
            assert!(!code.contains(bad), "probe.rs contains {bad}");
        }
        // The box scripts never write /cartridge or /out, and never POST.
        let mut mains = BTreeMap::new();
        mains.insert("cmd/srv".to_string(), "srv".to_string());
        let scripts = [
            crate::sandbox::probe::gather_script(),
            crate::sandbox::probe::go_build_script(&mains).unwrap(),
            crate::sandbox::probe::help_script(&["srv".into()], &["scripts/b.sh".into()]),
            crate::sandbox::probe::observe_script("srv", &["-addr".into(), "127.0.0.1:18700".into()], 18700, &["/api/health".into()]),
            crate::sandbox::probe::mcp_observe_script("srv-mcp"),
        ];
        for s in &scripts {
            for bad in ["> /cartridge", ">/cartridge", "-o /cartridge", "$OUT_DIR", "/out/", "-X POST", "--data", "-o /out"] {
                assert!(!s.contains(bad), "a probe script contains {bad}: {s}");
            }
        }
        assert!(scripts[1].contains("-o /tmp/probe/bin/"));
    }

    fn tree(root: &Path) -> Vec<(String, u64, Option<std::time::SystemTime>, Vec<u8>)> {
        let mut v = vec![];
        fn go(base: &Path, d: &Path, v: &mut Vec<(String, u64, Option<std::time::SystemTime>, Vec<u8>)>) {
            let mut es: Vec<_> = std::fs::read_dir(d).unwrap().flatten().collect();
            es.sort_by_key(|e| e.file_name());
            for e in es {
                let p = e.path();
                let md = std::fs::symlink_metadata(&p).unwrap();
                let rel = p.strip_prefix(base).unwrap().to_string_lossy().to_string();
                let body = if md.is_file() { std::fs::read(&p).unwrap() } else { vec![] };
                v.push((rel, md.len(), md.modified().ok(), body));
                if md.is_dir() {
                    go(base, &p, v);
                }
            }
        }
        go(root, root, &mut v);
        v
    }

    /// c3 (2026-12-15): REPLAY scored against the real library's saved
    /// surface and the real `reports/rea.coverage.{json,md}` were rewritten
    /// (byte-identical) during the run. The REPLAY scoring path in a shadow
    /// (surface copy, score, coverage report, gap overlay, mastery report and
    /// state, the library read) and the Workbench's coverage view while the
    /// shadow job runs write nothing under the real library.
    #[test]
    fn replay_scoring_in_a_shadow_never_writes_the_real_library() {
        let root = std::env::temp_dir().join(format!("dos-realguard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let real = root.join(LIBRARY_DIR);
        let lib = ".skill-library-ab-gap";
        let shadow = root.join(lib);
        let slug = "rea";
        let surface = cov::Surface { slug: slug.into(), scanned_ms: 1, help: "@@BIN rea\nUsage: rea\nCommands:\n  scan    Scan a file\n  info    Show info\n".into(), command_help: vec![("rea scan".into(), "Usage: rea scan [--json]\n".into())], veins: vec![], probe: None, flag_groups: vec![] };
        for l in [&real, &shadow] {
            std::fs::create_dir_all(l.join("skills/scan-w")).unwrap();
            std::fs::write(l.join("skills/scan-w/SKILL.md"), "---\nname: scan-w\nmetadata:\n  skillbridge-cartridge: rea\n  skillbridge-verified: pass\n---\nrun `rea scan --json`\n").unwrap();
        }
        std::fs::create_dir_all(real.join(REPORTS)).unwrap();
        std::fs::create_dir_all(shadow.join(REPORTS)).unwrap();
        std::fs::write(real.join(REPORTS).join("rea.surface.json"), serde_json::to_string(&surface).unwrap()).unwrap();
        // The real library's own coverage report, as the Workbench last saved it.
        let real_cov = cov::compute(&root, slug);
        assert!(real_cov.scanned && real_cov.total > 0);
        cov::write_report(&root, &real_cov);
        assert!(real.join(REPORTS).join("rea.coverage.json").is_file());
        let before = tree(&real);
        super::super::with_lib(lib, || {
            assert_eq!(lib_dir(), lib);
            // REPLAY: copy the real saved surface (read only), then score and report.
            std::fs::copy(real.join(REPORTS).join("rea.surface.json"), shadow.join(REPORTS).join("rea.surface.json")).unwrap();
            let _ = library(&root);
            let score = cov::compute(&root, slug);
            assert!(score.scanned);
            cov::write_report(&root, &score);
            let mut st = MasteryState::default();
            st.passes.push(row(0, "start", &score, &root, slug));
            let mut over = score.clone();
            cov::apply_retired(&mut over, &gaploop::retired(&st.gap));
            cov::write_report(&root, &over);
            save_state(&shadow, slug, &st);
            write_report(&shadow, slug, &st);
        });
        assert!(shadow.join(REPORTS).join("rea.coverage.json").is_file(), "the run's report is in the shadow");
        assert!(shadow.join(REPORTS).join("rea.mastery.json").is_file());
        // The Workbench view, outside the job's scope, while the shadow job runs.
        let view = cov::compute(&root, slug);
        let mut changed = view.clone();
        changed.total += 1;
        assert!(!cov::save_view_report(&root, &changed, true));
        assert_eq!(tree(&real), before, "a REPLAY in a shadow writes nothing under the real library");
        // With no shadow job, the view still saves the real report (changed content only).
        assert!(cov::save_view_report(&root, &view, false));
        assert_eq!(tree(&real), before, "an unchanged report is not rewritten");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn seed_from_real_copies_and_never_writes_the_real_library() {
        let root = std::env::temp_dir().join(format!("dos-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let real = root.join(LIBRARY_DIR);
        std::fs::create_dir_all(real.join("skills/scan-w/scripts")).unwrap();
        std::fs::create_dir_all(real.join("skills/scan-w/build")).unwrap();
        std::fs::create_dir_all(real.join("reports")).unwrap();
        std::fs::write(real.join("skills/scan-w/SKILL.md"), "---\nname: scan-w\nmetadata:\n  skillbridge-verified: pass\n---\nbody\n").unwrap();
        std::fs::write(real.join("skills/scan-w/scripts/verify.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(real.join("skills/scan-w/build/keep.txt"), "kept").unwrap();
        std::fs::write(real.join("reports/rea.surface.json"), "{}").unwrap();
        std::fs::create_dir_all(real.join("skills/no-md")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(real.join("skills/scan-w/SKILL.md"), real.join("skills/scan-w/link.md")).unwrap();
            std::os::unix::fs::symlink(real.join("skills/scan-w"), real.join("skills/linked-skill")).unwrap();
        }
        let before = tree(&real);
        let shadow = root.join(".skill-library-ab-gap");
        assert_eq!(seed_from_real(&real, &shadow).unwrap(), 1);
        let sw = shadow.join("skills/scan-w");
        assert_eq!(std::fs::read_to_string(sw.join("SKILL.md")).unwrap(), std::fs::read_to_string(real.join("skills/scan-w/SKILL.md")).unwrap());
        assert!(sw.join("scripts/verify.sh").is_file() && sw.join("build/keep.txt").is_file());
        assert!(!sw.join("link.md").exists() && !shadow.join("skills/linked-skill").exists() && !shadow.join("skills/no-md").exists());
        // Work in the shadow (what mining, prove and fix do) never reaches the real one.
        std::fs::write(sw.join("SKILL.md"), "changed").unwrap();
        std::fs::write(sw.join("link.md"), "new file in the shadow").unwrap();
        std::fs::remove_dir_all(sw.join("scripts")).unwrap();
        // Seeding again never overwrites what the shadow holds.
        assert_eq!(seed_from_real(&real, &shadow).unwrap(), 0);
        assert_eq!(std::fs::read_to_string(sw.join("SKILL.md")).unwrap(), "changed");
        assert_eq!(tree(&real), before, "the real library is unchanged");
        // Refused: the real library itself, a non-shadow name, a shadow inside the real one.
        assert!(seed_from_real(&real, &real).is_err());
        assert!(seed_from_real(&real, &root.join("elsewhere")).is_err());
        assert!(seed_from_real(&real, &real.join(".skill-library-x")).is_err());
        assert_eq!(tree(&real), before, "a refused seed writes nothing");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Snag 3 (smoke 2026-12-14): `library()` (via `migrate`) took the flag
    /// stage's `mastery-before/` for an old per-cartridge folder and deleted
    /// it, so every rung re-staged an already staged copy (four stacked
    /// wraps) and the give-up restore restored nothing.
    #[test]
    fn library_reads_keep_the_stage_before_copies() {
        let root = std::env::temp_dir().join(format!("dos-before-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lib = root.join(LIBRARY_DIR);
        for d in ["skills/s1/scripts", "mastery-before/s1/scripts", "sweep-before/s1/scripts"] {
            std::fs::create_dir_all(lib.join(d)).unwrap();
        }
        for d in ["skills/s1", "mastery-before/s1", "sweep-before/s1"] {
            std::fs::write(lib.join(d).join("SKILL.md"), "---\nname: s1\nmetadata:\n  skillbridge-verified: pass\n---\nbody\n").unwrap();
        }
        let n = library(&root).len();
        assert_eq!(n, 1);
        assert!(lib.join(BEFORE_DIR).join("s1/SKILL.md").is_file(), "the flag stage's before-copy survives a library read");
        assert!(lib.join(sweep::BEFORE_DIR).join("s1/SKILL.md").is_file(), "so does the sweep's");
        let _ = std::fs::remove_dir_all(&root);
    }


    #[test]
    fn mastery_state_without_give_ups_serializes_as_before() {
        let st = MasteryState::default();
        let j = serde_json::to_string(&st).unwrap();
        assert!(!j.contains("flag_gave_up"), "{j}");
        let back: MasteryState = serde_json::from_str(&j).unwrap();
        assert!(back.flag_gave_up.is_empty());
    }

    /// Fix 4: a skill the flag stage gave up on is remembered by its proof
    /// (or, proven before proofs existed, by its files) and not staged again
    /// until something changes.
    #[test]
    fn a_given_up_skill_is_remembered_until_it_changes() {
        let d = std::env::temp_dir().join(format!("dos-memo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(d.join("SKILL.md"), "---\nname: s\nmetadata:\n  skillbridge-verified: \"pass\"\n---\nx\n").unwrap();
        std::fs::write(d.join("scripts/verify.sh"), "tool x\n").unwrap();
        let m0 = flag_memo(&d);
        assert!(m0.starts_with("files:"), "{m0}");
        assert_eq!(flag_memo(&d), m0, "stable while nothing changes");
        // A re-verify that only rewrites the status lines is not a change.
        std::fs::write(d.join("SKILL.md"), "---\nname: s\nmetadata:\n  skillbridge-verified: \"fail\"\n  skillbridge-fail: \"x\"\n---\nx\n").unwrap();
        assert_eq!(flag_memo(&d), m0);
        std::fs::write(d.join("scripts/verify.sh"), "tool x --y\n").unwrap();
        assert_ne!(flag_memo(&d), m0, "a changed script is tried again");
        std::fs::create_dir_all(d.join("assets")).unwrap();
        std::fs::write(d.join("assets").join(super::super::PROOF_FILE), "h@pin1\n").unwrap();
        assert_eq!(flag_memo(&d), "h@pin1");
        let _ = std::fs::remove_dir_all(&d);
    }
}
