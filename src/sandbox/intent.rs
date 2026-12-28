//! INTENT LOOP (REPLAY `intent_loop`, off by default; used by the gap loop).
//!
//! The gap loop's targeted wet veins (one per command with its open flags,
//! one per shipped item, ...) become INTENTS, planned in code with no model:
//! "make a proven skill that exercises <cmd> with <flags>". Each intent gets
//! its OWN short agent-tools session (box_exec + verify_check) with a small
//! turn cap and only that intent's goal (the gap loop's lean list of related
//! library skills), so no session rereads a batch-long context.
//!
//! After a session SkillBridge's own verify run (the only thing that sets a
//! status) checks the intent's new skills, and code judges the intent:
//! pass (a passing skill exercises every target flag), or a concrete failure
//! (command not found, flag rejected, verify failed, no skill, flags still
//! missing, session ended early). A failure is fed back for ONE replan
//! session; after the item's tries run out (`gap_max_tries`) the gap loop
//! retires its items as unrunnable with that failure as the reason.
//!
//! Spend caps (run > intent, with a held-back reserve; `spendcap.rs`, written
//! for SkillBridge, see PROVENANCE in NOTICE) stop new intents before
//! the reserve, so the run's DERIVE DRY and PROVE stages always get to run.
//! Tools unavailable (no loopback server, not a container, Claude Code
//! missing, MCP refused) FAILS LOUD like tools mode: the run stops, the
//! vein stays queued and the miner card shows the error (no v1 fallback).
//!
//! Nothing here changes WHAT is mined (cartridge -> veins -> skills ->
//! prove) or the mining rules, and nothing names a cartridge.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use super::gaploop::{GapPlan, GapState};
use super::{skill_dirs, skill_text, status_of, meta, parse_front, tag_new_with, veins_done_by_skills, session_verdict, out_of_credits, clip_line, BatchEnd, Miner, SessionVerdict, ToolsFail, Vein};
use crate::sandbox::coop::{self, Turn};
use crate::sandbox::coverage::has_token;
use crate::sandbox::SandboxManager;

/// Default most tool calls (model turns) in one intent session.
pub const INTENT_TURNS: usize = 14;
/// Wall-clock cap of one intent session.
pub const INTENT_SECS: u64 = 600;
/// Replans after the first attempt (the attempts an intent gets are also
/// bounded by its items' tries left).
pub const MAX_REPLANS: u32 = 1;
/// Default share of the run budget kept back for DERIVE DRY and PROVE.
pub use crate::sandbox::spendcap::HOLD_BACK_PCT as RESERVE_PCT;
use crate::sandbox::spendcap::{session_tokens, Allowance, Tally};
/// Most failing commands quoted back in a replan.
const QUOTE_TURNS: usize = 3;

// ------------------------------------------------------------------ plan (no model)

/// One intent: one targeted wet vein of the gap plan, with the items it
/// must close.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Intent {
    /// The vein path (the skills' `skillbridge-vein`).
    pub path: String,
    pub kind: String,
    /// `<bin> <command>` for a command intent, else empty.
    pub cmd: String,
    /// Flags a passing skill must exercise (sorted, unique).
    pub flags: Vec<String>,
    /// Gap item keys it targets.
    pub items: Vec<String>,
    /// Sessions it may use (first try + replans), from its items' tries left.
    pub attempts: u32,
    /// A triage wish: what the agent needed (cleaned), else empty.
    pub wish: String,
}

/// The flag part of a flag item id (`<owner> --flag` -> `--flag`).
fn flag_of(id: &str) -> Option<&str> {
    id.rfind(" --").map(|p| &id[p + 1..])
}

/// The gap plan's wet veins as intents, keyed by vein path, grouped by
/// command the way the plan grouped them. `max_tries`: the run's
/// `gap_max_tries`; an intent gets at most 1 + MAX_REPLANS sessions and never
/// more than the fewest tries any of its items has left.
pub fn plan(p: &GapPlan, st: &GapState, max_tries: u32) -> BTreeMap<String, Intent> {
    let mut out = BTreeMap::new();
    for v in &p.wet {
        let items: Vec<String> = p.targeted.iter().filter(|(_, vp)| **vp == v.path).map(|(k, _)| k.clone()).collect();
        let mut flags: Vec<String> = items.iter().filter_map(|k| k.strip_prefix("flag:")).filter_map(flag_of).map(str::to_string).collect();
        flags.sort();
        flags.dedup();
        let used = items.iter().map(|k| st.items.get(k).map(|r| r.tries).unwrap_or(0)).max().unwrap_or(0);
        let left = max_tries.max(1).saturating_sub(used).max(1);
        out.insert(
            v.path.clone(),
            Intent { path: v.path.clone(), kind: v.kind.clone(), cmd: if v.kind == "command" { v.path.clone() } else { String::new() }, flags, items, attempts: left.min(1 + MAX_REPLANS), wish: String::new() },
        );
    }
    out
}

/// The intent's own line at the head of its goal.
pub fn intent_note(i: &Intent, cap: usize, tools: bool) -> String {
    let target = if !i.wish.is_empty() {
        format!("what an agent using this library needed and no proven skill could do: \"{}\" (the wish vein below has the user's request and what was tried)", i.wish)
    } else if !i.cmd.is_empty() {
        let mut t = format!("`{}`", i.cmd);
        if !i.flags.is_empty() {
            t.push_str(&format!(" with each of these flags: {}", i.flags.join(", ")));
        }
        t
    } else {
        "the vein below".to_string()
    };
    let check = if tools { "run verify_check on each skill until it passes, then reply with the final JSON" } else { "run each verify.sh once yourself" };
    format!("INTENT: make a proven skill that exercises {target}. Write it as /out/skills/<name>/ with SKILL.md, scripts/run.sh and scripts/verify.sh that run the real program on a small real input; {check}. Keep it to at most {cap} {}.", if tools { "tool calls" } else { "steps" })
}

// ------------------------------------------------------------------ judging an attempt (no model)

/// Why an attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailKind {
    CommandNotFound,
    FlagRejected,
    VerifyFailed,
    NoSkill,
    FlagsMissing,
    SessionFailed,
}

impl FailKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            FailKind::CommandNotFound => "command not found",
            FailKind::FlagRejected => "flag rejected",
            FailKind::VerifyFailed => "verify failed",
            FailKind::NoSkill => "no skill written",
            FailKind::FlagsMissing => "flags not exercised",
            FailKind::SessionFailed => "session ended early",
        }
    }
    fn hint(&self) -> &'static str {
        match self {
            FailKind::CommandNotFound => "The command was not found in the box. Find the real program name and path from the program's own --help and the cartridge's files (its package manifest, scripts, README) and use exactly that. If it truly does not exist in this box, write no skill and say so in the final JSON.",
            FailKind::FlagRejected => "The program refused a flag or its value. Read the command's --help again and use each flag exactly as listed, with a value it accepts. Drop a flag the help does not list.",
            FailKind::VerifyFailed => "Find the real cause in the box, then fix scripts/run.sh and scripts/verify.sh (and the SKILL.md Steps to match) so verify.sh proves the job on a small real input. Never fake output or weaken the checks.",
            FailKind::NoSkill => "No skill folder was written. Write /out/skills/<name>/SKILL.md with scripts/run.sh and scripts/verify.sh for this intent, then check it.",
            FailKind::FlagsMissing => "Add the missing flags to a skill's Steps and scripts (run them in the box) so a passing verify.sh exercises each one.",
            FailKind::SessionFailed => "The session ended before the work was checked. Do less per call: finish one skill and check it before anything else.",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub kind: FailKind,
    pub detail: String,
}

/// One of the intent's skills after SkillBridge's verify.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SkillResult {
    pub name: String,
    pub status: String,
    /// The verify's failure note (skillbridge-fail) or needs line.
    pub note: String,
    pub log_tail: String,
    /// The failing step of its verify.sh (`line N: <the step as written>`),
    /// from a trace of SkillBridge's own verify run; empty when unknown.
    pub step: String,
    /// The skill's text (SKILL.md and scripts), for the flag check.
    pub text: String,
}

// ------------------------------------------------------------------ failure evidence (generic)

/// Most error lines quoted from a verify log or a command's output.
const ERROR_LINES: usize = 6;
/// Characters of error lines quoted per skill.
pub const ERROR_CHARS: usize = 600;

const ERROR_WORDS: &[&str] = &["error", "fail", "fatal", "denied", "invalid", "unknown", "unrecogni", "not found", "no such", "refused", "cannot", "can't", "unable", "exception", "traceback", "panic", "usage:", "reject", "missing", "expected", "unsupported", "timed out", "abort", "\"ok\":false", "\"ok\": false", "not ok", "mismatch", "exit "];

fn has_error_word(l: &str) -> bool {
    let l = l.to_lowercase();
    ERROR_WORDS.iter().any(|w| l.contains(w))
}

/// Remove ANSI escape sequences (colors, cursor moves).
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' {
            if it.peek() == Some(&'[') {
                it.next();
                for d in it.by_ref() {
                    if d.is_ascii_alphabetic() || d == '~' {
                        break;
                    }
                }
            } else {
                it.next();
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// A progress / heartbeat / spinner line: a program telling the user it is
/// still working, never the error. Decided from the line's shape only.
pub fn is_progress_noise(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    if t.starts_with('{') && t.ends_with('}') {
        if let Ok(serde_json::Value::Object(o)) = serde_json::from_str::<serde_json::Value>(t) {
            if o.keys().any(|k| { let k = k.to_lowercase(); k.contains("error") || k == "ok" }) {
                return false;
            }
            let progressy = |k: &str| { let k = k.to_lowercase(); k.contains("progress") || k.contains("heartbeat") || k.contains("spinner") };
            if o.keys().any(|k| progressy(k)) {
                return true;
            }
            for key in ["type", "event", "kind", "level"] {
                if let Some(serde_json::Value::String(v)) = o.get(key) {
                    let v = v.to_lowercase();
                    if v.contains("progress") || v.contains("heartbeat") || v == "debug" || v == "trace" {
                        return true;
                    }
                }
            }
            if o.contains_key("total") && ["completed", "current", "done", "processed", "count"].iter().any(|k| o.contains_key(*k)) {
                return true;
            }
            return false;
        }
    }
    if has_error_word(t) {
        return false;
    }
    let first = t.chars().next().unwrap_or(' ');
    if ('\u{2800}'..='\u{28ff}').contains(&first) || "◐◓◑◒◴◷◶◵⣾⣽⣻⢿⡿⣟⣯⣷".contains(first) {
        return true;
    }
    let bar = t.chars().filter(|c| "█▓▒░■□━▉▊▋▌▍▎▏=#>".contains(*c)).count();
    let counted = t.contains('%') || t.split_whitespace().any(|w| { let mut p = w.split('/'); matches!((p.next(), p.next(), p.next()), (Some(a), Some(b), None) if !a.is_empty() && !b.is_empty() && a.chars().all(|c| c.is_ascii_digit()) && b.chars().all(|c| c.is_ascii_digit())) });
    if bar >= 5 && counted {
        return true;
    }
    // "  45%", "45% done", "[3/10] ..." with nothing else that reads as an error.
    let num_pct = t.split_whitespace().next().is_some_and(|w| w.ends_with('%') && w.trim_end_matches('%').chars().all(|c| c.is_ascii_digit() || c == '.') && w.len() > 1);
    num_pct
}

/// The lines of a verify log (or a command's output) that say what went
/// wrong: progress, spinner and heartbeat lines dropped (a carriage-return
/// overwrite keeps only its last state), lines that read as an error
/// preferred, the last few kept, capped at `cap` characters.
pub fn error_lines(log: &str, cap: usize) -> String {
    let mut kept: Vec<String> = vec![];
    for raw in log.lines() {
        let seg = raw.split('\r').rfind(|s| !s.trim().is_empty()).unwrap_or("");
        let l = strip_ansi(seg).trim().to_string();
        if is_progress_noise(&l) || kept.last() == Some(&l) {
            continue;
        }
        kept.push(l);
    }
    let errs: Vec<&String> = kept.iter().filter(|l| has_error_word(l)).collect();
    let pick: Vec<&String> = if errs.is_empty() { kept.iter().collect() } else { errs };
    let pick = &pick[pick.len().saturating_sub(ERROR_LINES)..];
    let joined = pick.iter().map(|l| clip_line(l, 240)).collect::<Vec<_>>().join(" / ");
    tail_chars(&joined, cap)
}

/// A verify's failure note (`verify.sh exit N: <last lines>`) with the
/// progress noise taken out of its quoted lines.
pub fn clean_note(note: &str) -> String {
    let Some((head, rest)) = note.split_once(": ").filter(|(h, _)| h.starts_with("verify.sh ")) else { return note.to_string() };
    let lines: Vec<&str> = rest.split(" / ").filter(|l| !is_progress_noise(l)).collect();
    if lines.is_empty() {
        head.to_string()
    } else {
        format!("{head}: {}", lines.join(" / "))
    }
}

/// The exit part of a verify failure note: `verify.sh exit 1`.
fn note_head(note: &str) -> &str {
    match note.split_once(": ") {
        Some((h, _)) if h.starts_with("verify.sh ") => h,
        _ => note,
    }
}

/// The failing step of a verify.sh, from an xtrace of its run (PS4
/// `+ <file>:<line>: `, or bash's plain `+ `). Only the script's own
/// top-level commands count (`+`, not `++` substitutions; not the lines of
/// a program or script it ran); the trap's cleanup and the `echo` / `exit`
/// of a `|| { echo ...; exit 1; }` handler are skipped. Returns
/// `line N: <the line as written in the script>` (or the traced command
/// when the trace has no line numbers).
pub fn failing_step(trace: &str, script: &str, script_name: &str) -> Option<String> {
    let src: Vec<&str> = script.lines().collect();
    let mut steps: Vec<(Option<usize>, String)> = vec![];
    let mut any_loc = false;
    for l in trace.lines() {
        let depth = l.chars().take_while(|c| *c == '+').count();
        if depth != 1 || !l[1..].starts_with(' ') {
            continue;
        }
        let rest = &l[2..];
        // `<file>:<line>: <command>` when PS4 carried the location.
        let loc = rest.split_once(": ").and_then(|(head, cmd)| {
            let (f, n) = head.rsplit_once(':')?;
            let n: usize = n.parse().ok()?;
            (!f.is_empty() && !f.contains(' ')).then(|| (f.to_string(), n, cmd.to_string()))
        });
        match loc {
            Some((f, n, cmd)) => {
                any_loc = true;
                if f == script_name {
                    steps.push((Some(n), cmd));
                }
            }
            None => steps.push((None, rest.to_string())),
        }
    }
    if any_loc {
        steps.retain(|(n, _)| n.is_some());
    }
    let first_word = |cmd: &str| -> String {
        let w = cmd.split_whitespace().find(|w| !(w.contains('=') && !w.starts_with('\'') && !w.starts_with('-'))).unwrap_or("");
        w.trim_matches(|c| c == '\'' || c == '"').to_string()
    };
    for (n, cmd) in steps.iter().rev() {
        let w = first_word(cmd);
        if matches!(w.as_str(), "echo" | "printf" | "exit" | "return" | "set" | "trap" | "") {
            continue;
        }
        match n {
            Some(n) => {
                let Some(line) = src.get(n.saturating_sub(1)) else { continue };
                // A trap's cleanup runs with a line number that isn't its
                // own: the command must be on the line it claims.
                if !line.contains(w.as_str()) {
                    continue;
                }
                return Some(format!("line {n}: {}", clip_line(line.trim(), 300)));
            }
            None => return Some(clip_line(cmd, 300)),
        }
    }
    None
}

/// A failure kind the program's own words show (no cartridge names).
pub fn classify(text: &str) -> Option<FailKind> {
    let l = text.to_lowercase();
    const FLAG: &[&str] = &["unknown option", "unrecognized option", "unrecognised option", "unknown flag", "invalid option", "unexpected argument", "no such option", "unknown argument", "unrecognized arguments", "illegal option", "unknown long option", "flag provided but not defined"];
    const CMD: &[&str] = &["command not found", ": not found", "exit 127", "executable file not found", "no such command", "unknown command"];
    if FLAG.iter().any(|w| l.contains(w)) {
        return Some(FailKind::FlagRejected);
    }
    if CMD.iter().any(|w| l.contains(w)) {
        return Some(FailKind::CommandNotFound);
    }
    None
}

fn tail_chars(s: &str, n: usize) -> String {
    let t = s.trim();
    let c = t.chars().count();
    if c <= n {
        t.to_string()
    } else {
        format!("…{}", t.chars().skip(c - n).collect::<String>())
    }
}

/// The last failing tool calls, quoted (command and its error lines).
/// `about`: only calls that ran one of these skills or a skill script
/// (empty: any call).
fn failing_turns(turns: &[Turn], about: &[&str]) -> Vec<String> {
    let relevant = |t: &Turn| about.is_empty() || about.iter().any(|n| t.command.contains(n)) || t.command.contains("scripts/verify.sh") || t.command.contains("scripts/run.sh");
    let mut v: Vec<String> = turns.iter().rev().filter(|t| t.code.is_some_and(|c| c != 0) && relevant(t)).take(QUOTE_TURNS).map(|t| format!("$ {} -> exit {}: {}", clip_line(&t.command, 160), t.code.unwrap_or(-1), error_lines(&t.output, 300))).collect();
    v.reverse();
    v
}

/// Did the attempt reach the intent's goal? Pass: a passing skill, and
/// every target flag appears in a passing skill. Else the concrete failure.
pub fn judge(i: &Intent, skills: &[SkillResult], turns: &[Turn], crashed: Option<&str>) -> Option<Failure> {
    let passing: Vec<&SkillResult> = skills.iter().filter(|s| s.status == "pass").collect();
    let failing: Vec<String> = skills
        .iter()
        .filter(|s| s.status != "pass")
        .map(|s| {
            if s.step.is_empty() {
                let note = clean_note(&s.note);
                format!("{}: SkillBridge's verify gave {}{}{}", s.name, s.status, if note.is_empty() { String::new() } else { format!(" ({note})") }, if s.log_tail.is_empty() { String::new() } else { format!("; verify.log ends: {}", s.log_tail) })
            } else {
                format!("{}: SkillBridge's verify gave {} ({}). Failing step, verify.sh {}{}", s.name, s.status, note_head(&s.note), s.step, if s.log_tail.is_empty() { String::new() } else { format!(". Its error lines: {}", s.log_tail) })
            }
        })
        .collect();
    // Exploration calls are evidence only when no skill was written; when
    // skills failed, only calls that ran them, and none once verify's own
    // trace named the failing step.
    let unpassed: Vec<&str> = skills.iter().filter(|s| s.status != "pass").map(|s| s.name.as_str()).collect();
    let quoted = if skills.is_empty() {
        failing_turns(turns, &[])
    } else if skills.iter().any(|s| s.status != "pass" && !s.step.is_empty()) {
        vec![]
    } else {
        failing_turns(turns, &unpassed)
    };
    let evidence = |head: Vec<String>| -> String {
        let mut v = head;
        if !quoted.is_empty() {
            v.push(format!("Failing commands in the box:\n{}", quoted.join("\n")));
        }
        if let Some(c) = crashed {
            v.push(format!("The session ended early: {}", clip_line(c, 200)));
        }
        v.join("\n")
    };
    if !passing.is_empty() {
        let missing: Vec<String> = i.flags.iter().filter(|f| !passing.iter().any(|s| has_token(&s.text, f))).cloned().collect();
        if missing.is_empty() {
            return None;
        }
        let detail = evidence(vec![format!("Passing skill(s) {} do not exercise: {}.", passing.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", "), missing.join(", "))].into_iter().chain(failing).collect());
        let kind = match classify(&detail) {
            Some(FailKind::FlagRejected) => FailKind::FlagRejected,
            _ => FailKind::FlagsMissing,
        };
        return Some(Failure { kind, detail });
    }
    if skills.is_empty() {
        let detail = evidence(vec!["No skill folder was written under /out/skills.".to_string()]);
        let kind = classify(&detail).unwrap_or(if crashed.is_some() { FailKind::SessionFailed } else { FailKind::NoSkill });
        return Some(Failure { kind, detail });
    }
    let detail = evidence(failing);
    let kind = classify(&detail).unwrap_or(if crashed.is_some() && skills.iter().all(|s| s.status == "untested") { FailKind::SessionFailed } else { FailKind::VerifyFailed });
    Some(Failure { kind, detail })
}

/// The replan note: the concrete failure, what to do, and the skills to
/// fix in place.
pub fn replan_note(f: &Failure, attempt: u32, of: u32, skills: &[String]) -> String {
    format!(
        "REPLAN (attempt {attempt} of {of}) for this intent. The last attempt failed SkillBridge's check: {}.\n{}\nWhat to do: {}\n{}",
        f.kind.as_str(),
        clip_line(&f.detail, 1600),
        f.kind.hint(),
        if skills.is_empty() { "No skill from the last attempt is left to fix.".to_string() } else { format!("Skills from the last attempt (fix them in place, keep their names): {}", skills.join(", ")) }
    )
}

/// The retire reason the gap loop records for an intent that ran out of
/// tries: `unrunnable` when the program itself refused (command not found,
/// flag rejected), else `not proven` with what failed last.
pub fn retire_reason(f: &Failure) -> String {
    let first = f.detail.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let head = match f.kind {
        FailKind::CommandNotFound | FailKind::FlagRejected => "unrunnable",
        _ => "not proven",
    };
    format!("{head}: {}: {}", f.kind.as_str(), clip_line(first, 180))
}

// ------------------------------------------------------------------ run state

/// What one intent did in a run (read by the gap loop's try count).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntentRec {
    /// Sessions that ran to an end (a usage wall mid-session doesn't count).
    pub attempts: u32,
    /// pass | fail | cut
    pub outcome: String,
    /// The retire reason when it failed.
    pub fail: String,
}

/// The intents of the current targeted mining run.
#[derive(Debug, Default)]
pub struct IntentRun {
    pub plan: BTreeMap<String, Intent>,
    pub recs: BTreeMap<String, IntentRec>,
    /// Session turn cap per intent (REPLAY `intent_turns`).
    pub turns: usize,
    /// The ledger refused a new intent: wet stops, dry and prove go on.
    pub budget_out: bool,
}

/// How one attempt's session ended.
enum AttemptEnd {
    /// It ran (to its end, a cap, or a crash that counts as a failed attempt).
    Ran { turns: Vec<Turn>, crashed: Option<String>, spend: Tally },
    /// Tools can't run here: the run stops loud (no fallback).
    Unavailable(ToolsFail, String),
    /// A usage wall: the run stops (resumable).
    Wall(BatchEnd, Tally),
    Stopped,
}

impl Miner {
    /// A targeted wet run in intent mode (REPLAY `intent_loop`, gap loop only).
    pub(super) fn intent_mode_on(&self) -> bool {
        super::in_bench() && self.intent_on.load(Ordering::SeqCst) && self.gap_targets.lock().is_ok_and(|t| t.is_some())
    }

    pub(super) fn intent_turns(&self) -> usize {
        self.intents.lock().ok().and_then(|r| r.as_ref().map(|r| r.turns)).unwrap_or(INTENT_TURNS).max(1)
    }

    pub(super) fn intent_budget_out(&self) -> bool {
        self.intents.lock().ok().and_then(|r| r.as_ref().map(|r| r.budget_out)).unwrap_or(false)
    }

    fn intent_grant(&self) -> Option<Allowance> {
        match self.intent_ledger.lock() {
            Ok(l) => match l.as_ref() {
                Some(l) => l.next_allowance(),
                None => Some(Allowance::of(0, 0)),
            },
            Err(_) => Some(Allowance::of(0, 0)),
        }
    }

    fn ledger_record(&self, s: Tally) {
        if let Ok(mut l) = self.intent_ledger.lock() {
            if let Some(l) = l.as_mut() {
                l.charge(s);
            }
        }
    }

    fn ledger_intent_done(&self, s: Tally) {
        if let Ok(mut l) = self.intent_ledger.lock() {
            if let Some(l) = l.as_mut() {
                l.close_intent(s);
            }
        }
    }

    pub(super) fn ledger_summary(&self) -> String {
        self.intent_ledger.lock().ok().and_then(|l| l.as_ref().map(|l| l.summary())).unwrap_or_default()
    }

    fn intent_rec(&self, path: &str, rec: IntentRec) {
        if let Ok(mut r) = self.intents.lock() {
            if let Some(r) = r.as_mut() {
                r.recs.insert(path.to_string(), rec);
            }
        }
    }

    /// Verify (SkillBridge's own run, which sets the status) every skill of
    /// the intent that is new or changed since its last verify. Returns the
    /// skills' results.
    #[allow(clippy::too_many_arguments)]
    async fn intent_verify(&self, sandbox: &SandboxManager, id: &str, out_skills: &Path, before: &[String], taken: &[String], lean: bool, fps: &mut HashMap<String, (u64, String)>, verified: &mut Vec<String>, credited: &mut Vec<(String, std::path::PathBuf)>) -> Vec<SkillResult> {
        let new: Vec<String> = skill_dirs(out_skills).into_iter().filter(|n| !before.contains(n)).collect();
        let names = tag_new_with(out_skills, &new, "wet", taken, lean);
        // The dedup gate: a draft that exactly duplicates a proven skill is
        // dropped (not proved) and the proven skill stands for the intent.
        let slug = new.first().and_then(|n| std::fs::read_to_string(out_skills.join(n).join("SKILL.md")).ok()).and_then(|m| meta(&parse_front(&m), "skillbridge-cartridge").map(str::to_string)).unwrap_or_default();
        let names = match super::super::runconfig::root() {
            Some(root) if !names.is_empty() => {
                let fresh: Vec<String> = names.iter().filter(|n| !fps.contains_key(*n)).cloned().collect();
                let (kept, credits) = self.dedup_new(&root, &slug, out_skills, fresh).await;
                for c in credits {
                    let d = if out_skills.join(&c.skill).join("SKILL.md").is_file() { out_skills.join(&c.skill) } else { root.join(super::lib_dir()).join("skills").join(&c.skill) };
                    if !credited.iter().any(|x| x.0 == c.skill) {
                        credited.push((c.skill.clone(), d));
                    }
                }
                names.into_iter().filter(|n| kept.contains(n) || fps.contains_key(n)).collect()
            }
            _ => names,
        };
        let mut out = vec![];
        for (n, d) in credited.iter() {
            out.push(SkillResult { name: n.clone(), status: "pass".into(), note: "an existing proven skill (dedup gate)".into(), text: skill_text(d), ..Default::default() });
        }
        for n in names {
            let dir = out_skills.join(&n);
            let fp = crate::sandbox::boxtool::skill_fingerprint(&dir);
            if fps.get(&n).map(|x| x.0) != Some(fp) {
                // The same verify run, traced, so a failure can name its step.
                let mut trace = String::new();
                self.verify_one_traced(sandbox, id, &dir, &mut trace).await;
                let script = std::fs::read_to_string(dir.join("scripts").join("verify.sh")).unwrap_or_default();
                let step = failing_step(&trace, &script, "verify.sh").unwrap_or_default();
                fps.insert(n.clone(), (crate::sandbox::boxtool::skill_fingerprint(&dir), step));
                if !verified.contains(&n) {
                    verified.push(n.clone());
                }
            }
            let f = parse_front(&std::fs::read_to_string(dir.join("SKILL.md")).unwrap_or_default());
            let status = status_of(&f);
            let note = meta(&f, "skillbridge-fail").or(meta(&f, "skillbridge-needs")).unwrap_or("").trim().to_string();
            let log = std::fs::read_to_string(dir.join("assets").join("verify.log")).unwrap_or_default();
            let failed = status == "fail";
            let step = if failed { fps.get(&n).map(|x| x.1.clone()).unwrap_or_default() } else { String::new() };
            out.push(SkillResult { name: n.clone(), log_tail: if status == "pass" { String::new() } else { error_lines(&log, ERROR_CHARS) }, note, step, text: skill_text(&dir), status });
        }
        out
    }

    /// One intent: a short session, SkillBridge's verify, the judge, and at
    /// most one replan with the concrete failure. Returns how it ended, the
    /// vein when the intent concluded (pass, or out of attempts), and the
    /// skills it already verified (the batch doesn't verify them again).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn intent_run(&self, sandbox: &Arc<SandboxManager>, id: &str, cart: &Path, session: &super::super::Session, out_skills: &Path, vein: &Vein, goal_base: &str, taken: &[String], lean: bool, steps: &mut usize) -> (BatchEnd, Vec<String>, Vec<String>) {
        let slug = session.slug.clone();
        let intent = self.intents.lock().ok().and_then(|r| r.as_ref().and_then(|r| r.plan.get(&vein.path).cloned())).unwrap_or_else(|| Intent { path: vein.path.clone(), kind: vein.kind.clone(), attempts: 1 + MAX_REPLANS, ..Default::default() });
        let allowed = intent.attempts.clamp(1, 1 + MAX_REPLANS);
        let turns_cap = self.intent_turns();
        let before = skill_dirs(out_skills);
        let mut fps: HashMap<String, (u64, String)> = HashMap::new();
        let mut verified: Vec<String> = vec![];
        let mut credited: Vec<(String, std::path::PathBuf)> = vec![];
        let mut note: Option<String> = None;
        let mut attempt = 0u32;
        let mut used = Tally::default();
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return (BatchEnd::Done, vec![], verified);
            }
            let Some(grant) = self.intent_grant() else {
                if let Ok(mut r) = self.intents.lock() {
                    if let Some(r) = r.as_mut() {
                        r.budget_out = true;
                    }
                }
                self.log(format!("{slug}: intent budget: the run is at its reserve ({}); no new intent session, so DERIVE DRY and PROVE get the rest", self.ledger_summary())).await;
                if attempt > 0 {
                    // The intent ran at least once: what it did counts.
                    self.intent_rec(&intent.path, IntentRec { attempts: attempt, outcome: "cut".into(), fail: String::new() });
                }
                return (BatchEnd::Done, vec![], verified);
            };
            let cap = turns_cap.min(grant.turn_steps()).max(1);
            attempt += 1;
            let goal = format!("{}\n{}{}", intent_note(&intent, cap, true), goal_base, note.as_ref().map(|n| format!("\n\n{n}")).unwrap_or_default());
            self.log(format!("{slug} · P2: intent {} (attempt {attempt} of {allowed}, up to {cap} turns{})", intent.path, if intent.flags.is_empty() { String::new() } else { format!("; {} flag(s)", intent.flags.len()) })).await;
            let end = self.intent_session(sandbox, id, cart, session, out_skills, vein, &goal, cap, attempt, steps).await;
            match end {
                AttemptEnd::Unavailable(kind, why) => {
                    // Fail loud (as tools mode): no fallback to the one-step
                    // path. Skills this intent already proved are kept; the
                    // vein stays queued; the miner card shows the error.
                    let proved: HashMap<String, u64> = verified
                        .iter()
                        .filter(|n| std::fs::read_to_string(out_skills.join(n).join("SKILL.md")).is_ok_and(|m| status_of(&parse_front(&m)) == "pass"))
                        .map(|n| (n.clone(), crate::sandbox::boxtool::skill_fingerprint(&out_skills.join(n))))
                        .collect();
                    let kept = self.tools_failed(&slug, &format!("{slug}/wet/intent {}", intent.path), kind, &why, out_skills, &before, &[vein], &proved).await;
                    return (BatchEnd::ToolsFailed, kept, verified);
                }
                AttemptEnd::Stopped => {
                    self.intent_verify(sandbox, id, out_skills, &before, taken, lean, &mut fps, &mut verified, &mut credited).await;
                    return (BatchEnd::Done, vec![], verified);
                }
                AttemptEnd::Wall(e, s) => {
                    self.ledger_record(s);
                    // Nothing is left unverified; the cut attempt is no try.
                    self.intent_verify(sandbox, id, out_skills, &before, taken, lean, &mut fps, &mut verified, &mut credited).await;
                    if attempt > 1 {
                        self.intent_rec(&intent.path, IntentRec { attempts: attempt - 1, outcome: "cut".into(), fail: String::new() });
                    }
                    return (e, vec![], verified);
                }
                AttemptEnd::Ran { turns, crashed, spend } => {
                    self.ledger_record(spend);
                    used.tokens += spend.tokens;
                    used.turns += spend.turns;
                    let res = self.intent_verify(sandbox, id, out_skills, &before, taken, lean, &mut fps, &mut verified, &mut credited).await;
                    let tally: Vec<String> = res.iter().map(|r| format!("{} {}", r.name, r.status)).collect();
                    match judge(&intent, &res, &turns, crashed.as_deref()) {
                        None => {
                            self.log(format!("{slug}: intent {} passed on attempt {attempt}: {}", intent.path, tally.join(", "))).await;
                            self.intent_rec(&intent.path, IntentRec { attempts: attempt, outcome: "pass".into(), fail: String::new() });
                            self.ledger_intent_done(used);
                            return (BatchEnd::Done, vec![intent.path.clone()], verified);
                        }
                        Some(f) if attempt >= allowed => {
                            let why = retire_reason(&f);
                            self.log(format!("{slug}: intent {} failed attempt {attempt} of {allowed} ({}); out of attempts: {why}", intent.path, f.kind.as_str())).await;
                            self.intent_rec(&intent.path, IntentRec { attempts: attempt, outcome: "fail".into(), fail: why });
                            self.ledger_intent_done(used);
                            return (BatchEnd::Done, vec![intent.path.clone()], verified);
                        }
                        Some(f) => {
                            self.log(format!("{slug}: intent {} failed attempt {attempt} ({}): replanning with the failure{}", intent.path, f.kind.as_str(), if tally.is_empty() { String::new() } else { format!(" [{}]", tally.join(", ")) })).await;
                            let names: Vec<String> = res.iter().filter(|r| r.status != "pass").map(|r| r.name.clone()).collect();
                            note = Some(replan_note(&f, attempt + 1, allowed, &names));
                        }
                    }
                }
            }
        }
    }

    /// One attempt as a short agent-tools session for the intent's one vein.
    #[allow(clippy::too_many_arguments)]
    async fn intent_session(&self, sandbox: &Arc<SandboxManager>, id: &str, cart: &Path, session: &super::super::Session, out_skills: &Path, vein: &Vein, goal: &str, cap: usize, attempt: u32, steps: &mut usize) -> AttemptEnd {
        use crate::sandbox::claude_code::{SessionEnd, StreamEvent};
        use crate::sandbox::taskroute as tr;
        let slug = session.slug.clone();
        let (base, version, bin) = match self.ready_for_tools(sandbox, id).await {
            Ok(x) => x,
            Err(why) => return AttemptEnd::Unavailable(ToolsFail::StartFailed, why),
        };
        let v2 = self.v2.load(Ordering::SeqCst);
        if v2 {
            if let Some(until) = tr::cooling(tr::strong_breaker()) {
                return AttemptEnd::Wall(BatchEnd::Parked(until), Tally::default());
            }
        }
        let system = coop::system_prompt_tools(cart, session);
        let model = std::env::var("SKILLBRIDGE_CLAUDE_MODEL").ok();
        let mut cooled = false;
        loop {
            let before = skill_dirs(out_skills);
            let tok = crate::sandbox::boxtool::open(crate::sandbox::boxtool::BoxCtx { sandbox: sandbox.clone(), box_id: id.to_string(), slug: slug.clone(), out_skills: out_skills.to_path_buf(), max_calls: cap });
            let args = crate::sandbox::claude_code::session_args(&system, &tok.url(&base), cap, &version, model.as_deref());
            let cwd = std::env::temp_dir().join("skillbridge-p2").join(&tok.token()[..16]);
            let prompt = coop::goal_prompt(goal);
            let step0 = *steps;
            let t0 = std::time::Instant::now();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamEvent>();
            let todo = [vein];
            let end: SessionEnd = {
                let url = tok.url(&base);
                let run = self.run_tools_session(&bin, &args, &cwd, &prompt, &tok, out_skills, &todo, attempt as usize, INTENT_SECS, &tx, (&system, &url, cap));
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
            let turns = tok.turns();
            drop(tok);
            *steps += calls;
            self.status.lock().await.step = *steps;
            let res: std::result::Result<usize, String> = if end.is_error { Err(if end.text.is_empty() { end.subtype.clone() } else { end.text.clone() }) } else { Ok(end.text.len()) };
            let model_name = if end.model.is_empty() { "claude-code".to_string() } else { end.model.clone() };
            tr::record_measured(&slug, tr::TaskKind::WetVein, tr::Tier::Strong, &model_name, system.len() + prompt.len(), &res, t0, "session:intent", &end.usage, end.turns);
            self.ab_add(|a| {
                a.steps += calls;
                a.claude_processes += 1;
                a.sessions += 1;
                a.turns += end.turns;
                a.usage.add(&end.usage);
            });
            let spend = Tally { tokens: session_tokens(&end.usage), turns: end.turns.max(calls as u64).max(1) };
            let finished = veins_done_by_skills(out_skills, &before, &todo).len();
            return match session_verdict(&end, dead, finished) {
                SessionVerdict::Stopped => AttemptEnd::Stopped,
                SessionVerdict::Success | SessionVerdict::Partial => {
                    if v2 {
                        tr::close(tr::strong_breaker());
                    }
                    AttemptEnd::Ran { turns, crashed: None, spend }
                }
                SessionVerdict::Fail(k @ (ToolsFail::StartFailed | ToolsFail::McpRefused), why) => AttemptEnd::Unavailable(k, why),
                SessionVerdict::Fail(_, why) => AttemptEnd::Ran { turns, crashed: Some(why), spend },
                SessionVerdict::Errored(e) => match tr::classify(&e) {
                    tr::ErrClass::Wall(ep) => {
                        self.log(format!("{slug} · P2 error: {}", clip_line(&e, 240))).await;
                        if v2 {
                            let until = tr::cooling(tr::strong_breaker()).unwrap_or_else(|| tr::trip_wall(tr::strong_breaker(), ep));
                            AttemptEnd::Wall(BatchEnd::Parked(until), spend)
                        } else {
                            AttemptEnd::Wall(BatchEnd::OutOfCredits, spend)
                        }
                    }
                    tr::ErrClass::Transient if !cooled => {
                        cooled = true;
                        self.ledger_record(spend);
                        let until = tr::trip_transient(tr::strong_breaker());
                        self.log(format!("{slug} · P2 is still rate-limited; cooling {} s, then the same intent attempt again", until.saturating_sub(tr::now_s()))).await;
                        while tr::now_s() < until {
                            if self.stop.load(Ordering::SeqCst) {
                                return AttemptEnd::Stopped;
                            }
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                        tr::close(tr::strong_breaker());
                        continue;
                    }
                    _ if out_of_credits(&e) => {
                        self.log(format!("{slug} · P2 error: {}", clip_line(&e, 240))).await;
                        AttemptEnd::Wall(BatchEnd::OutOfCredits, spend)
                    }
                    _ => AttemptEnd::Ran { turns, crashed: Some(e), spend },
                },
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::gaploop::GapRec;

    fn v(kind: &str, path: &str) -> Vein {
        Vein { kind: kind.into(), path: path.into(), title: String::new() }
    }

    fn turn(cmd: &str, out: &str, code: i32) -> Turn {
        Turn { command: cmd.into(), output: out.into(), code: Some(code), note: None }
    }

    fn sk(name: &str, status: &str, text: &str) -> SkillResult {
        SkillResult { name: name.into(), status: status.into(), text: text.into(), ..Default::default() }
    }

    #[test]
    fn intents_are_planned_in_code_grouped_by_command() {
        let mut p = GapPlan { wet: vec![v("command", "tool a"), v("shipped-skill", "skills/x/SKILL.md")], ..Default::default() };
        for (k, vp) in [("command:tool a", "tool a"), ("flag:tool a --z", "tool a"), ("flag:tool a --b", "tool a"), ("flag:tool a --b", "tool a"), ("shipped:x", "skills/x/SKILL.md"), ("flag:tool c --q", "wet:other")] {
            p.targeted.insert(k.into(), vp.into());
        }
        let mut st = GapState::default();
        st.items.insert("flag:tool a --z".into(), GapRec { tries: 1, ..Default::default() });
        let m = plan(&p, &st, 2);
        assert_eq!(m.len(), 2, "one intent per wet vein; dry veins stay with DERIVE DRY");
        let a = &m["tool a"];
        assert_eq!(a.cmd, "tool a");
        assert_eq!(a.flags, vec!["--b".to_string(), "--z".to_string()]);
        assert_eq!(a.items.len(), 3);
        assert_eq!(a.attempts, 1, "an item with 1 of 2 tries used leaves one attempt");
        let s = &m["skills/x/SKILL.md"];
        assert!(s.cmd.is_empty() && s.flags.is_empty());
        assert_eq!(s.attempts, 2, "first try + one replan");
        let note = intent_note(a, 14, true);
        assert!(note.contains("`tool a` with each of these flags: --b, --z") && note.contains("verify_check") && note.contains("14 tool calls"));
        assert!(intent_note(s, 9, false).contains("9 steps"));
    }

    #[test]
    fn failures_are_classified_from_the_programs_own_words() {
        assert_eq!(classify("sh: 1: frob: not found"), Some(FailKind::CommandNotFound));
        assert_eq!(classify("bash: frob: command not found"), Some(FailKind::CommandNotFound));
        assert_eq!(classify("error: unknown option '--fast'"), Some(FailKind::FlagRejected));
        assert_eq!(classify("error: Found argument '--x' which wasn't expected, or isn't valid: unexpected argument"), Some(FailKind::FlagRejected));
        assert_eq!(classify("assertion failed: want 3 got 2"), None);
    }

    #[test]
    fn judge_passes_only_when_a_passing_skill_exercises_every_flag() {
        let i = Intent { path: "tool a".into(), cmd: "tool a".into(), flags: vec!["--b".into(), "--z".into()], attempts: 2, ..Default::default() };
        assert_eq!(judge(&i, &[sk("s1", "pass", "tool a --b x --z")], &[], None), None);
        let f = judge(&i, &[sk("s1", "pass", "tool a --b x")], &[], None).unwrap();
        assert_eq!(f.kind, FailKind::FlagsMissing);
        assert!(f.detail.contains("--z") && !f.detail.contains("--b,"), "{}", f.detail);
        let f = judge(&i, &[sk("s1", "pass", "tool a --b")], &[turn("tool a --z 1", "error: unknown option '--z'", 2)], None).unwrap();
        assert_eq!(f.kind, FailKind::FlagRejected);
        let f = judge(&i, &[], &[turn("tool a --help", "sh: 1: tool: not found", 127)], None).unwrap();
        assert_eq!(f.kind, FailKind::CommandNotFound);
        assert!(f.detail.contains("$ tool a --help -> exit 127"), "{}", f.detail);
        assert_eq!(judge(&i, &[], &[], None).unwrap().kind, FailKind::NoSkill);
        assert_eq!(judge(&i, &[], &[], Some("crash")).unwrap().kind, FailKind::SessionFailed);
        let mut bad = sk("s1", "fail", "x");
        bad.note = "verify.sh exit 1: want 3".into();
        bad.log_tail = "want 3 got 2".into();
        let f = judge(&i, &[bad], &[], None).unwrap();
        assert_eq!(f.kind, FailKind::VerifyFailed);
        assert!(f.detail.contains("s1: SkillBridge's verify gave fail (verify.sh exit 1: want 3); verify.log ends: want 3 got 2"), "{}", f.detail);
    }

    #[test]
    fn replan_carries_the_concrete_failure_and_retire_names_it() {
        let f = Failure { kind: FailKind::FlagRejected, detail: "s1: SkillBridge's verify gave fail (verify.sh exit 2: error: unknown option '--z')".into() };
        let n = replan_note(&f, 2, 2, &["s1".into()]);
        assert!(n.starts_with("REPLAN (attempt 2 of 2)"));
        assert!(n.contains("flag rejected") && n.contains("unknown option '--z'") && n.contains("fix them in place, keep their names): s1"));
        assert!(n.contains(FailKind::FlagRejected.hint()));
        let r = retire_reason(&f);
        assert!(r.starts_with("unrunnable: flag rejected: s1:"), "{r}");
        let v = retire_reason(&Failure { kind: FailKind::VerifyFailed, detail: "s1: want 3".into() });
        assert_eq!(v, "not proven: verify failed: s1: want 3", "only the program's own refusal is called unrunnable");
    }

    #[test]
    fn the_intent_code_names_no_cartridge() {
        let me = include_str!("intent.rs");
        let code = &me[..me.find("#[cfg(test)]").unwrap()];
        for w in ["\"rea", "rea_", " rea ", "artex\"", "ghidra", "jadx", "--token", "--llms", "--schema", "--format"] {
            assert!(!code.to_lowercase().contains(w), "cartridge-specific word {w:?} in intent.rs");
        }
        assert!(!code.contains("skillbridge-verified\", \"") && !code.contains("set_meta("), "intent code never writes a status");
    }

    /// Snag 1 (smoke 2026-12-14): the replan evidence was a program's
    /// progress lines and an unrelated exploration command. Generic: any
    /// JSON progress/heartbeat line, spinners and bars are dropped.
    #[test]
    fn error_lines_drop_progress_noise_and_keep_the_error() {
        let log = "{\"x_progress\":{\"phase\":\"hash\",\"completed\":0,\"total\":1,\"message\":\"Hashing\"}}\n{\"event\":\"progress\",\"pct\":50}\n{\"done\":3,\"total\":9}\n⠋ working\n[#####.....] 50% 5/10\r[##########] 100% 10/10\n\u{1b}[31merror: unknown output path 'summary.locations'\u{1b}[0m\n{\"ok\":false,\"error\":{\"code\":\"BAD_PATH\"}}\n42%\n";
        let e = error_lines(log, ERROR_CHARS);
        assert!(e.contains("error: unknown output path 'summary.locations'"), "{e}");
        assert!(e.contains("\"ok\":false"), "an error envelope is kept: {e}");
        assert!(!e.contains("progress") && !e.contains("Hashing") && !e.contains("⠋") && !e.contains("50%") && !e.contains("\u{1b}"), "{e}");
        // Nothing that reads as an error: the last real lines, noise still gone.
        let e = error_lines("{\"progress\":1}\nwant 3\ngot 2\n{\"progress\":2}\n", 600);
        assert_eq!(e, "want 3 / got 2");
        assert!(error_lines(&"x".repeat(5000), 600).chars().count() <= 601, "capped");
        assert_eq!(clean_note("verify.sh exit 1: {\"a_progress\":{\"n\":1}} / {\"a_progress\":{\"n\":2}}"), "verify.sh exit 1");
        assert_eq!(clean_note("verify.sh exit 1: want 3"), "verify.sh exit 1: want 3");
        assert_eq!(clean_note("needs: an android device"), "needs: an android device");
    }

    #[test]
    fn the_failing_step_comes_from_the_scripts_own_trace() {
        let script = "#!/usr/bin/env bash\nset -euo pipefail\nT=$(mktemp -d); trap 'rm -rf \"$T\"' EXIT\ntool a --x > \"$T/a\"\ngrep -q want \"$T/a\" || { echo \"missing want\"; exit 1; }\necho OK\n";
        // set -e stop at a command, then the trap's cleanup
        let tr = "+ verify.sh:2: set -euo pipefail\n++ verify.sh:3: mktemp -d\n+ verify.sh:3: T=/tmp/t1\n+ verify.sh:3: trap 'rm -rf \"$T\"' EXIT\n+ run.sh:4: tool a --x\n+ verify.sh:4: tool a --x\n+ verify.sh:1: rm -rf /tmp/t1\n";
        assert_eq!(failing_step(tr, script, "verify.sh").as_deref(), Some("line 4: tool a --x > \"$T/a\""));
        // `cmd || { echo; exit 1; }`: the command, not its handler
        let tr2 = "+ verify.sh:4: tool a --x\n+ verify.sh:5: grep -q want /tmp/t1/a\n+ verify.sh:5: echo 'missing want'\n+ verify.sh:5: exit 1\n+ verify.sh:1: rm -rf /tmp/t1\n";
        assert_eq!(failing_step(tr2, script, "verify.sh").as_deref(), Some("line 5: grep -q want \"$T/a\" || { echo \"missing want\"; exit 1; }"));
        // plain `+ ` (no PS4 location): the traced command
        assert_eq!(failing_step("+ tool a --x\n+ echo no\n+ exit 2\n", script, "verify.sh").as_deref(), Some("tool a --x"));
        assert_eq!(failing_step("", script, "verify.sh"), None);
    }

    #[test]
    fn judge_quotes_the_failing_step_not_exploration() {
        let i = Intent { path: "tool a".into(), cmd: "tool a".into(), flags: vec!["--x".into()], attempts: 2, ..Default::default() };
        let mut bad = sk("s1", "fail", "tool a --x");
        bad.note = "verify.sh exit 1: {\"p_progress\":{\"n\":1}} / {\"p_progress\":{\"n\":2}}".into();
        bad.step = "line 4: tool a --x > \"$T/a\"".into();
        bad.log_tail = "error: bad path".into();
        let explore = turn("tool a --schema | node -e 'JSON.parse(s)'", "SyntaxError: not valid JSON", 1);
        let f = judge(&i, std::slice::from_ref(&bad), std::slice::from_ref(&explore), None).unwrap();
        assert!(f.detail.contains("s1: SkillBridge's verify gave fail (verify.sh exit 1). Failing step, verify.sh line 4: tool a --x > \"$T/a\". Its error lines: error: bad path"), "{}", f.detail);
        assert!(!f.detail.contains("JSON.parse") && !f.detail.contains("progress"), "{}", f.detail);
        // No trace: still no unrelated exploration, but a call that ran the skill is quoted.
        bad.step.clear();
        let mine = turn("bash /out/skills/s1/scripts/verify.sh", "error: bad path", 1);
        let f = judge(&i, &[bad], &[explore, mine], None).unwrap();
        assert!(f.detail.contains("$ bash /out/skills/s1/scripts/verify.sh -> exit 1: error: bad path") && !f.detail.contains("JSON.parse"), "{}", f.detail);
        assert!(f.detail.contains("(verify.sh exit 1)") && !f.detail.contains("progress"), "{}", f.detail);
    }
}
