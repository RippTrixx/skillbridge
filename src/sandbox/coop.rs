//! Co-op AI ("Player 2"): the model works inside a live box one step at a
//! time. Each step it reads the cartridge's own guides, the goal and what
//! happened so far, then proposes one shell command. The player runs it
//! (or turns on Auto), and the output feeds the next step.
//!
//! Nothing here is specific to any program: the guides come from the repo.

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Session;
use crate::kernel::providers::{ChatRequest, LlmProvider, Message};
use crate::Result;

/// How many earlier steps the model sees, and how much of each output.
const HISTORY: usize = 8;
/// Command output P2 sees per step. 2,000 cut skills mid-file and made P2
/// reread them for whole batches (2026-12-12).
const OUTPUT_CHARS: usize = 8_000;
const GUIDE_CHARS: usize = 9_000;
const SKILL_DESC_CHARS: usize = 160;
const SKILLS_CHARS: usize = 24_000;
const README_CHARS: usize = 16_000;
const GUIDES_TOTAL: usize = 40_000;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Turn {
    /// The command that ran (empty when the player skipped it).
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub code: Option<i32>,
    /// A note from the player ("use the 720p preset").
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Step {
    /// What P2 says to the player.
    pub say: String,
    /// The one command it wants to run next, if any.
    pub run: Option<String>,
    /// True when it thinks the goal is met (or needs the player).
    pub done: bool,
    pub model: String,
    /// True when no model key is set and the offline walkthrough answered.
    pub simulated: bool,
}

pub fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let head: String = s.chars().take(n / 3).collect();
    let tail: String = s.chars().rev().take(n * 2 / 3).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{head}\n...[cut]...\n{tail}")
}

/// Top of the tree, so the model knows where things are.
fn tree(dir: &Path) -> String {
    let mut v: Vec<String> = vec![];
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n == ".dos" || n == "node_modules" || n == ".venv" {
                continue;
            }
            v.push(if e.path().is_dir() { format!("{n}/") } else { n });
        }
    }
    v.sort();
    v.truncate(80);
    v.join("  ")
}

/// Markdown with the HTML, badges and image-only lines taken out, so a README
/// that opens with a wall of shields doesn't eat the model's reading budget.
pub fn readable(md: &str) -> String {
    let mut out = String::with_capacity(md.len());
    let mut in_comment = false;
    for line in md.lines() {
        let t = line.trim();
        if in_comment {
            if t.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if t.starts_with("<!--") {
            in_comment = !t.contains("-->");
            continue;
        }
        // strip tags
        let mut l = String::with_capacity(line.len());
        let mut depth = 0;
        for c in line.chars() {
            match c {
                '<' => depth += 1,
                '>' if depth > 0 => depth -= 1,
                _ if depth == 0 => l.push(c),
                _ => {}
            }
        }
        let lt = l.trim();
        // image/badge-only lines and bare video links carry nothing to follow
        let bare = {
            // drop ![alt](src) images, then every (target) group
            let mut x = String::new();
            let mut it = lt.chars().peekable();
            let mut skip_alt = false;
            while let Some(c) = it.next() {
                if c == '!' && it.peek() == Some(&'[') {
                    skip_alt = true;
                    continue;
                }
                if skip_alt {
                    if c == ']' {
                        skip_alt = false;
                    }
                    continue;
                }
                if c == '(' {
                    let mut d = 1;
                    for n in it.by_ref() {
                        if n == '(' { d += 1; }
                        if n == ')' { d -= 1; if d == 0 { break; } }
                    }
                    continue;
                }
                x.push(c);
            }
            x
        };
        if !lt.is_empty() && lt.contains("](") && bare.trim().trim_matches(|c: char| c == '[' || c == ']' || c.is_whitespace() || c == '|' || c == '·').is_empty() {
            continue;
        }
        if lt.starts_with("https://") && !lt.contains(' ') && lt.len() > 40 {
            continue;
        }
        if lt.is_empty() && out.ends_with("\n\n") {
            continue;
        }
        out.push_str(l.trim_end());
        out.push('\n');
    }
    out
}

/// Does this heading look like the part of a README that says how to use it?
fn how_to(heading: &str) -> bool {
    let h = heading.to_lowercase();
    ["quick start", "quickstart", "getting started", "get started", "install", "usage", "how to use", "how it works", "try it", "setup", "set up", "run ", "running", "start", "example", "tutorial", "first"]
        .iter()
        .any(|k| h.contains(k))
}

/// The README's how-to sections first (in their order), then the rest, up to `budget`.
pub fn focus_readme(md: &str, budget: usize) -> String {
    let text = readable(md);
    let mut secs: Vec<(String, String)> = vec![];
    let mut cur = (String::new(), String::new());
    let mut fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fence = !fence;
        }
        if !fence && line.starts_with('#') {
            secs.push(std::mem::take(&mut cur));
            cur.0 = line.trim_start_matches('#').trim().to_string();
        }
        cur.1.push_str(line);
        cur.1.push('\n');
    }
    secs.push(cur);
    let mut out = String::new();
    let mut used = vec![false; secs.len()];
    for pass in 0..2 {
        for (i, (h, body)) in secs.iter().enumerate() {
            if used[i] || (pass == 0 && !how_to(h)) {
                continue;
            }
            if out.len() + body.len() > budget {
                if pass == 1 {
                    continue;
                }
                let room = budget.saturating_sub(out.len());
                if room > 400 {
                    out.push_str(&clip(body, room));
                    used[i] = true;
                }
                continue;
            }
            out.push_str(body);
            used[i] = true;
        }
    }
    out
}

pub fn system_prompt(cart: &Path, s: &Session, mine: bool) -> String {
    let p = &s.play;
    let mut guides = String::new();
    // The README is the rulebook: its how-to sections go first, whole.
    let readme = ["README.md", "readme.md", "README.markdown", "README.rst", "README.txt", "README"].iter().find(|f| cart.join(f).is_file());
    if let Some(r) = readme {
        if let Ok(t) = std::fs::read_to_string(cart.join(r)) {
            guides.push_str(&format!("\n===== {r} (THE RULEBOOK: follow its quick start / usage steps exactly) =====\n{}\n", focus_readme(&t, README_CHARS)));
        }
    }
    for g in &p.guides {
        if guides.len() > GUIDES_TOTAL || Some(&g.as_str()) == readme {
            continue;
        }
        if let Ok(t) = std::fs::read_to_string(cart.join(g)) {
            guides.push_str(&format!("\n----- {g} -----\n{}\n", clip(&readable(&t), GUIDE_CHARS)));
        }
    }
    let mut out = format!(
        "You are Player 2, a co-op agent working inside a throwaway Linux box for the cartridge \"{name}\".\n\
         Box facts: working dir /cartridge (a copy of the repo; changes vanish on eject). Anything the player should see or keep goes in /out (the player's Files /out tab shows and opens it; it is saved on eject).\n\
         Runtime: {kind}. Install step: {setup} ({status}). Internet: {net}. App port: $PORT ({port}); servers must bind 0.0.0.0.\n\
         Start command (the player's START button runs it in the background): {start}.\n\
         Each command runs with `sh -c`, non-interactive, max 120 s. Never start long-running servers yourself; tell the player to press START.\n\
         No sudo, no apt (capabilities are dropped). Install tools with the repo's own package manager.\n\n\
         HOW TO PLAY (strict):\n\
         1. The README below is the rulebook. Follow its Quick start / Getting started / Usage steps to the letter, in the order written, using the exact commands and example inputs it gives. Do not invent your own demo, do not pick a different example, and never make diagrams, docs or apps about this box, SkillBridge or yourself.\n\
         2. Your first reply lists the README steps you will follow (numbered, short) in `say`, and runs step 1. In each later `say`, name which README step you are on.\n\
         3. When the README says to give an AI agent a prompt or to install it into an agent, you are that agent: read the skill/instructions files it points to (SKILL.md, llms.txt, AGENTS.md) and carry out its example prompt exactly as written, inside the box.\n\
         4. If a step can't run in the box (needs a GUI, an account, a paid key, another app), say which step and why in one sentence, then continue with the next README step. Don't substitute something else.\n\
         5. If the player's goal asks for something specific, do that the way the README or a matching skill (SKILLS below) says to; if neither covers it, say so before improvising.\n\
         6. Save what the player should see (rendered files, images, videos, reports) under /out, and say the file name.\n\n\
         Reply with ONLY one JSON object: {{\"say\": \"short message to the player\", \"run\": \"one shell command or null\", \"done\": true|false}}.\n\
         Top of the repo: {tree}\n{guides}",
        name = s.name,
        kind = p.kind,
        setup = p.setup.as_deref().unwrap_or("none"),
        status = p.setup_status,
        net = if s.spec.network == super::Network::Open { "on" } else { "off" },
        port = s.spec.app_port.map(|x| x.to_string()).unwrap_or_else(|| "none".into()),
        start = p.start.as_deref().unwrap_or("none found"),
        tree = tree(cart),
    );
    if mine {
        out.push_str(MINE_RULES);
    } else {
        out.push_str(&skills_brief(cart));
    }
    out
}

/// The cartridge's mined skills, as P2 sees them in play: dry first (the
/// prompts a user types), then wet (how it works, source to front end).
pub fn skills_brief(cart: &Path) -> String {
    let dir = cart.join(".dos").join("skills");
    let Ok(rd) = std::fs::read_dir(&dir) else { return String::new() };
    let mut rows: Vec<(bool, String)> = vec![];
    for e in rd.flatten() {
        let Ok(md) = std::fs::read_to_string(e.path().join("SKILL.md")) else { continue };
        let f = super::miner::parse_front(&md);
        let dry = md.contains("skillbridge-kind: dry");
        let name = e.file_name().to_string_lossy().to_string();
        let run = super::miner::meta(&f, "skillbridge-run").filter(|_| super::miner::meta(&f, "skillbridge-verified") == Some("pass"));
        rows.push((dry, format!("- {name} [{}{}]: {}", if dry { "dry" } else { "wet" }, if run.is_some() { ", RUN" } else { "" }, clip(&f.description.replace('\n', " "), SKILL_DESC_CHARS))));
    }
    if rows.is_empty() {
        return String::new();
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut list = String::new();
    let mut shown = 0;
    for (_, r) in &rows {
        if list.len() + r.len() > SKILLS_CHARS {
            break;
        }
        list.push_str(r);
        list.push('\n');
        shown += 1;
    }
    if shown < rows.len() {
        list.push_str(&format!("...and {} more: ls /cartridge/.dos/skills\n", rows.len() - shown));
    }
    let mut fixes = String::new();
    if let Ok(rd) = std::fs::read_dir(cart.join(".dos").join("fixes")) {
        let mut v: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.starts_with('F') && n.ends_with(".md")).collect();
        v.sort();
        if !v.is_empty() {
            fixes = format!(
                "FIX LOG: past skill fixes, one readable file each, named by id (F101, F102...): {}. When the player names a fix id, `cat /cartridge/.dos/fixes/<id>-*.md` and use it. Before you change a failing skill, read its past fixes and don't repeat what already failed.\n",
                clip(&v.iter().map(|n| n.trim_end_matches(".md")).collect::<Vec<_>>().join(", "), 2000)
            );
        }
    }
    format!(
        "\n\nSKILLS (mined from this program by SkillBridge; dry = what a user asks for, wet = how it works, source to front end):\n\
         When the player asks how the program works or asks for something it does, pick the matching DRY skill, `cat /cartridge/.dos/skills/<name>/SKILL.md`, and carry out its Steps exactly. A skill marked RUN has a proven script: run `bash /cartridge/.dos/skills/<name>/scripts/run.sh <the user's inputs>` (its usage line says which) instead of retyping the Steps. It names the wet skills behind it; read those for how it works inside, or when a step fails. Use only what the skills, the source and the README say.\n{fixes}{list}"
    )
}

// ------------------------------------------------------------------ lean prompt (SKILLBRIDGE_P2_LEAN)
//
// Same facts, same rules, fewer tokens per step. MINE_RULES is appended
// byte for byte. The order is fixed so the stable part comes first (box
// facts, the play rules, MINE_RULES, the tree) and the API's prompt cache
// can reuse it from step to step: the README and guides go last, and only
// on a batch's first step; later steps get a one-line pointer instead.

/// Older steps' command and output, clipped to this in lean mode (the
/// newest step keeps the full `OUTPUT_CHARS`).
pub const LEAN_OLD_CHARS: usize = 1_500;
/// How many earlier steps lean mode shows (each clipped, so more fit).
pub const LEAN_HISTORY: usize = 12;

/// The README file the system prompt reads, if any.
fn readme_name(cart: &Path) -> Option<&'static str> {
    ["README.md", "readme.md", "README.markdown", "README.rst", "README.txt", "README"].into_iter().find(|f| cart.join(f).is_file())
}

/// README (focused) and guides, exactly as `system_prompt` builds them.
pub fn guides_text(cart: &Path, s: &Session) -> String {
    let mut guides = String::new();
    let readme = readme_name(cart);
    if let Some(r) = readme {
        if let Ok(t) = std::fs::read_to_string(cart.join(r)) {
            guides.push_str(&format!("\n===== {r} (THE RULEBOOK: follow its quick start / usage steps exactly) =====\n{}\n", focus_readme(&t, README_CHARS)));
        }
    }
    for g in &s.play.guides {
        if guides.len() > GUIDES_TOTAL || Some(g.as_str()) == readme {
            continue;
        }
        if let Ok(t) = std::fs::read_to_string(cart.join(g)) {
            guides.push_str(&format!("\n----- {g} -----\n{}\n", clip(&readable(&t), GUIDE_CHARS)));
        }
    }
    guides
}

/// The one line later lean steps get instead of the README and guides.
pub fn guides_pointer(cart: &Path, s: &Session) -> String {
    let mut files: Vec<String> = readme_name(cart).map(|r| vec![r.to_string()]).unwrap_or_default();
    for g in &s.play.guides {
        if !files.contains(g) && cart.join(g).is_file() {
            files.push(g.clone());
        }
    }
    if files.is_empty() {
        return "\nGUIDES: this repo has no README or guides.\n".into();
    }
    format!("\nGUIDES: {} were shown in full on this batch's first step; `cat /cartridge/<file>` to reread one.\n", files.join(", "))
}

/// Box facts and the play rules, worded tighter. Same facts and the same
/// six rules as `system_prompt`; `reply` is the reply-format line.
fn lean_preamble(cart: &Path, s: &Session, reply: &str) -> String {
    let p = &s.play;
    format!(
        "You are Player 2, a co-op agent in a throwaway Linux box for the cartridge \"{name}\".\n\
         Box: working dir /cartridge (a repo copy; changes vanish on eject). Put what the player should see or keep in /out (shown in the Files /out tab, saved on eject).\n\
         Runtime: {kind}. Install: {setup} ({status}). Internet: {net}. App port: $PORT ({port}); servers bind 0.0.0.0. START button runs: {start}.\n\
         Each command runs with `sh -c`, non-interactive, max 120 s. Never start long-running servers; tell the player to press START. No sudo, no apt (capabilities dropped); install tools with the repo's own package manager.\n\n\
         HOW TO PLAY (strict):\n\
         1. The README is the rulebook: follow its Quick start / Getting started / Usage steps to the letter, in order, with its exact commands and example inputs. No demo of your own, no other example, never diagrams, docs or apps about this box, SkillBridge or yourself.\n\
         2. First reply: list the README steps you will follow (numbered, short) in `say` and run step 1. Each later `say` names the README step you are on.\n\
         3. When the README says to give an AI agent a prompt or install it into an agent, you are that agent: read the files it points to (SKILL.md, llms.txt, AGENTS.md) and carry out its example prompt exactly, inside the box.\n\
         4. A step that can't run in the box (GUI, account, paid key, another app): say which and why in one sentence, then go on to the next README step. Don't substitute.\n\
         5. A specific goal from the player: do it the way the README or a matching skill says; if neither covers it, say so before improvising.\n\
         6. Save what the player should see (files, images, videos, reports) under /out and say the file name.\n\n\
         {reply}\n",
        name = s.name,
        kind = p.kind,
        setup = p.setup.as_deref().unwrap_or("none"),
        status = p.setup_status,
        net = if s.spec.network == super::Network::Open { "on" } else { "off" },
        port = s.spec.app_port.map(|x| x.to_string()).unwrap_or_else(|| "none".into()),
        start = p.start.as_deref().unwrap_or("none found"),
    ) + &format!("Top of the repo: {}\n", tree(cart))
}

const REPLY_ONE_JSON: &str = "Reply with ONLY one JSON object: {\"say\": \"short message to the player\", \"run\": \"one shell command or null\", \"done\": true|false}.";

/// Lean system prompt for one mining step. `first`: the batch's first step
/// (README and guides in full); later steps get the pointer line.
pub fn system_prompt_lean(cart: &Path, s: &Session, mine: bool, first: bool) -> String {
    let mut out = lean_preamble(cart, s, REPLY_ONE_JSON);
    if mine {
        out.push_str(MINE_RULES);
        out.push('\n');
    } else {
        out.push_str(&skills_brief(cart));
        out.push('\n');
    }
    if first {
        out.push_str(&guides_text(cart, s));
    } else {
        out.push_str(&guides_pointer(cart, s));
    }
    out
}

/// Lean user prompt: the goal, then the last `LEAN_HISTORY` steps; every
/// step but the newest has its command and output clipped to
/// `LEAN_OLD_CHARS` (the files are still in the box to reread).
pub fn user_prompt_lean(goal: &str, history: &[Turn]) -> String {
    let mut t = format!("GOAL: {goal}\n");
    let skip = history.len().saturating_sub(LEAN_HISTORY);
    if skip > 0 {
        t.push_str(&format!("({skip} earlier step(s) not shown)\n"));
    }
    let last = history.len().saturating_sub(1);
    for (i, h) in history.iter().enumerate().skip(skip) {
        if h.command.is_empty() {
            t.push_str(&format!("\nSTEP {}: (player skipped your command)\n", i + 1));
        } else {
            let (cmd, out) = if i == last { (h.command.clone(), clip(&h.output, OUTPUT_CHARS)) } else { (clip(&h.command, LEAN_OLD_CHARS), clip(&h.output, LEAN_OLD_CHARS)) };
            t.push_str(&format!("\nSTEP {}: $ {}\nexit {}\n{}\n", i + 1, cmd, h.code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()), out));
        }
        if let Some(n) = h.note.as_deref().filter(|n| !n.trim().is_empty()) {
            t.push_str(&format!("PLAYER NOTE: {n}\n"));
        }
    }
    t.push_str("\nWhat is the next step? JSON only.");
    t
}

// ------------------------------------------------------------------ agent tools (SKILLBRIDGE_P2_TOOLS)

/// Replaces the one-JSON reply line in tools mode.
pub const TOOLS_RULES: &str = "TOOLS MODE: run every command with SkillBridge's `box_exec` tool (server `skillbridge`) (one shell command per call, `sh -c` in this box, max 120 s; output comes back clipped head and tail). Chain heredocs as usual to write files. Keep calls few and purposeful. When every vein in the batch is mined, stop calling tools and reply with ONLY one JSON object: {\"say\": \"<one-line tally: veins read, skills written>\", \"done\": true}.";

/// What the read-only helpers in /opt/sb-helpers do (on PATH in box_exec).
pub const HELPER_INDEX: &str = "HELPERS (read-only, on PATH inside box_exec; they draft, SkillBridge's own verify run after the batch is what counts):\n\
- `mine-cmd <bin> <cmd...>`: reads `<bin> <cmd> --help` (and `--schema` when listed) and drafts /out/skills/<name>/SKILL.md + scripts/verify.sh with TODOs to finish. Never overwrites an existing skill folder.\n\
- `find-fixture <type> [--to <dir>]`: copies a real sample file (elf, apk, pe, pcap, json, zip, deb, ...) from the fixture bank into the current dir (or --to) and prints path, size, sha256. No type: lists the types.\n\
- `verify_check` tool (`{\"skill\": \"<name>\"}`): runs SkillBridge's own pre-checks and the skill's verify.sh in this box and returns pass/fail with the exact reason. Advisory only: it never writes SKILL.md or any status.\n";

/// Marks where the generic rules end and the cartridge's own text begins
/// (a cache block boundary on newer Claude Code; plain text elsewhere).
pub const DYNAMIC_BOUNDARY: &str = "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__";

/// The system prompt for one agent-tools session (one batch). Sent once.
pub fn system_prompt_tools(cart: &Path, s: &Session) -> String {
    let mut out = lean_preamble(cart, s, TOOLS_RULES);
    out.push('\n');
    out.push_str(HELPER_INDEX);
    out.push_str(MINE_RULES);
    out.push_str(&format!("\n{DYNAMIC_BOUNDARY}\n"));
    out.push_str(&guides_text(cart, s));
    out
}

/// The user prompt for a session: the batch goal only (no step history).
pub fn goal_prompt(goal: &str) -> String {
    format!("GOAL: {goal}\n\nWork through every vein with box_exec, then reply with the final JSON.")
}

/// box_exec's answer to the model: the exit line, then the output clipped
/// head and tail the same way v1 clips a step's output.
pub fn exec_for_model(code: Option<i32>, output: &str, timed_out: bool) -> String {
    if timed_out {
        return format!("timed out after 120 s\n{}", clip(output, OUTPUT_CHARS));
    }
    format!("exit {}\n{}", code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()), clip(output, OUTPUT_CHARS))
}

/// Extra rules for MINE SKILLS mode (they override HOW TO PLAY steps 1-2).
pub const MINE_RULES: &str = "\n\nMODE: SKILL MINING. This is a mining operation: every capability this program has is gold. The goal lists this batch's veins (files in /cartridge, or commands). Work through every vein in the batch:\n\
1. Read it (cat / sed -n, or `<cli> --help` for a CLI vein). One vein can hold several skills: each documented command, workflow, file format it handles, tool, or recipe is its own skill. A vein with nothing an agent could do (pure background, legal, internals) yields none; say so in one line.\n\
2. For each skill write /out/skills/<name>/SKILL.md in the Agent Skills format (agentskills.io/specification): YAML front matter with `name:` (lowercase letters, digits and single hyphens, max 64, same as the folder) and `description:` (max 1024 chars: what it does, then `Use when ...` with the keywords someone would say), optional `compatibility:` (what it needs: node, network, Ghidra...), and `metadata:` with `skillbridge-vein: <vein path>`. Never write `skillbridge-verified`: SkillBridge sets it. Body under 500 lines: When to use, Setup, Steps (exact commands from the docs, placeholders for inputs), Inputs, Outputs, Example, Edge cases. Long detail goes in references/<topic>.md, helper code in scripts/, sample files in assets/.\n\
3. PROVE EVERY SKILL END TO END. For each skill also write /out/skills/<name>/scripts/verify.sh: a short bash script that runs the skill's REAL command on a tiny input (fixtures in /out/skills/<name>/assets/) and exits non-zero when the output is wrong. Run it once yourself. SkillBridge runs every verify.sh itself after the batch and sets the status from its exit code; scripts that only echo, grep docs, list files or use `|| true` are rejected as FAILED. If a skill truly can't run in this box, write no script and add `skillbridge-needs: <what it needs>` (e.g. `an Android device over adb`, `a GPU`, `network`); for pure reference, `skillbridge-needs: reference`.\n\
4. Write several skills per command with chained heredocs (mkdir -p ... && cat > .../SKILL.md <<'SKILL' ... SKILL). Don't rewrite skills already listed in the goal. Don't stop at the first few: extract every distinct capability in these veins.\n\
5. In batch 1 only, also write /out/skills/REPORT.md starting with `Verdict: MINE` or `Verdict: SKIP` and 2-4 lines on why.\n\
When every vein in this batch is mined, give a one-line tally (veins read, skills written) and set done=true.";

pub fn user_prompt(goal: &str, history: &[Turn]) -> String {
    let mut t = format!("GOAL: {goal}\n");
    let skip = history.len().saturating_sub(HISTORY);
    if skip > 0 {
        t.push_str(&format!("({skip} earlier step(s) not shown)\n"));
    }
    for (i, h) in history.iter().enumerate().skip(skip) {
        if h.command.is_empty() {
            t.push_str(&format!("\nSTEP {}: (player skipped your command)\n", i + 1));
        } else {
            t.push_str(&format!(
                "\nSTEP {}: $ {}\nexit {}\n{}\n",
                i + 1,
                h.command,
                h.code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
                clip(&h.output, OUTPUT_CHARS)
            ));
        }
        if let Some(n) = h.note.as_deref().filter(|n| !n.trim().is_empty()) {
            t.push_str(&format!("PLAYER NOTE: {n}\n"));
        }
    }
    t.push_str("\nWhat is the next step? JSON only.");
    t
}

/// Pull the JSON object out of a model reply (tolerates code fences / prose).
pub fn parse_reply(text: &str) -> Option<(String, Option<String>, bool)> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    let v: Value = serde_json::from_str(text.get(start..=end)?).ok()?;
    let say = v.get("say").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let run = v.get("run").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty() && *s != "null").map(String::from);
    let done = v.get("done").and_then(Value::as_bool).unwrap_or(run.is_none());
    Some((say, run, done))
}

/// Offline walkthrough used when no model key is set: it tours the
/// cartridge with real commands so the loop is playable, and says plainly
/// that real help needs a key.
pub fn simulated(s: &Session, history: &[Turn]) -> Step {
    let p = &s.play;
    let guide = p.guides.first().cloned();
    let steps: Vec<(String, Option<String>)> = vec![
        ("Let me look around the cartridge first.".into(), Some("ls -la | head -n 40".into())),
        match &guide {
            Some(g) => (format!("Reading {g}, the repo's own guide."), Some(format!("head -n 60 '{g}'"))),
            None => ("No guide in this repo, so I'll check the file types.".into(), Some("find . -maxdepth 2 -type f | head -n 40".into())),
        },
        (
            format!("Checking the {} toolchain inside the box.", p.kind),
            Some(
                match p.icon.as_str() {
                    "node" => "node --version && npm --version",
                    "python" => "python --version && (ls .venv/bin | head -n 20 || true)",
                    "rust" => "cargo --version",
                    "go" => "go version",
                    "cpp" => "gcc --version | head -n 1",
                    _ => "uname -a",
                }
                .into(),
            ),
        ),
    ];
    let i = history.len();
    let model = "simulated".to_string();
    match steps.get(i) {
        Some((say, run)) => Step { say: say.clone(), run: run.clone(), done: false, model, simulated: true },
        None => Step {
            say: match &p.start {
                Some(st) => format!("I've toured it. PRESS START runs `{st}`. Add a model key in Settings and I can work on your goal for real."),
                None => "I've toured it. Add a model key in Settings and I can work on your goal for real.".into(),
            },
            run: None,
            done: true,
            model,
            simulated: true,
        },
    }
}

/// One co-op step with a real model.
pub async fn step(provider: Arc<dyn LlmProvider>, cart: &Path, s: &Session, goal: &str, history: &[Turn], mine: bool) -> Result<Step> {
    let req = ChatRequest {
        system: system_prompt(cart, s, mine),
        messages: vec![Message { role: "user".into(), content: user_prompt(goal, history) }],
        max_tokens: if mine { 6000 } else { 1200 },
    };
    let res = provider.complete(&req).await?;
    Ok(match parse_reply(&res.text) {
        Some((say, run, done)) => Step { say, run, done, model: res.model, simulated: false },
        None => Step { say: clip(res.text.trim(), 400), run: None, done: true, model: res.model, simulated: false },
    })
}

/// Prompt style for one step: the v1 text, or the lean one.
pub fn step_prompts(cart: &Path, s: &Session, goal: &str, history: &[Turn], mine: bool, lean: bool) -> (String, String) {
    if lean {
        (system_prompt_lean(cart, s, mine, history.is_empty()), user_prompt_lean(goal, history))
    } else {
        (system_prompt(cart, s, mine), user_prompt(goal, history))
    }
}

fn to_step(text: &str, model: String) -> Step {
    match parse_reply(text) {
        Some((say, run, done)) => Step { say, run, done, model, simulated: false },
        None => Step { say: clip(text.trim(), 400), run: None, done: true, model, simulated: false },
    }
}

/// `step_claude_code` with prompts already built (lean / measured runs);
/// also returns Claude Code's usage block.
pub async fn step_claude_code_with(system: &str, user: &str) -> Result<(Step, super::claude_code::Usage)> {
    let (text, model, usage) = super::claude_code::ask_within_usage(system, user, 180).await?;
    Ok((to_step(&text, format!("Claude Code · {}", model.trim_start_matches("claude-"))), usage))
}

/// `step_routed` with prompts already built (lean / measured runs).
pub async fn step_routed_with(kernel: &Arc<crate::kernel::Kernel>, slug: &str, system: &str, user: &str, mine: bool) -> Result<Step> {
    use super::taskroute::{ask, TaskKind};
    let r = ask(kernel, slug, TaskKind::WetVein, None, system, user, if mine { 6000 } else { 1200 }, 180).await?;
    Ok(to_step(&r.text, r.model))
}

/// `step` (a router provider) with prompts already built.
pub async fn step_with(provider: Arc<dyn LlmProvider>, system: &str, user: &str, mine: bool) -> Result<Step> {
    let req = ChatRequest { system: system.into(), messages: vec![Message { role: "user".into(), content: user.into() }], max_tokens: if mine { 6000 } else { 1200 } };
    let res = provider.complete(&req).await?;
    Ok(to_step(&res.text, res.model))
}

/// One co-op step on the player's own Claude plan, through Claude Code.
pub async fn step_claude_code(cart: &Path, s: &Session, goal: &str, history: &[Turn], mine: bool) -> Result<Step> {
    let (text, model) = super::claude_code::ask(&system_prompt(cart, s, mine), &user_prompt(goal, history)).await?;
    let model = format!("Claude Code · {}", model.trim_start_matches("claude-"));
    Ok(match parse_reply(&text) {
        Some((say, run, done)) => Step { say, run, done, model, simulated: false },
        None => Step { say: clip(text.trim(), 400), run: None, done: true, model, simulated: false },
    })
}

/// Miner v2: one mining step through the task router (a wet P2 step is a
/// Strong task: Claude Code on the player's plan; parked while it cools).
pub async fn step_routed(kernel: &Arc<crate::kernel::Kernel>, cart: &Path, s: &Session, goal: &str, history: &[Turn], mine: bool) -> Result<Step> {
    use super::taskroute::{ask, TaskKind};
    let r = ask(kernel, &s.slug, TaskKind::WetVein, None, &system_prompt(cart, s, mine), &user_prompt(goal, history), if mine { 6000 } else { 1200 }, 180).await?;
    Ok(match parse_reply(&r.text) {
        Some((say, run, done)) => Step { say, run, done, model: r.model, simulated: false },
        None => Step { say: clip(r.text.trim(), 400), run: None, done: true, model: r.model, simulated: false },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readme_focus_puts_quick_start_first_and_drops_badges() {
        let md = "<p align=\"center\"><img src=\"x.svg\"/></p>\n[![Stars](https://img.shields.io/x)](https://g)\n# Tool\nIntro text.\n## Sponsors\nBuy stuff.\n## Quick start\n```\n# not a heading\nnpm i tool\n```\nThen run it.\n";
        let r = readable(md);
        assert!(!r.contains("shields"));
        assert!(!r.contains("<p"));
        let f = focus_readme(md, 10_000);
        assert!(f.find("## Quick start").unwrap() < f.find("## Sponsors").unwrap());
        assert!(f.contains("npm i tool"));
        let small = focus_readme(md, 70);
        assert!(small.contains("Quick start"));
        assert!(!small.contains("Sponsors"));
    }

    #[test]
    fn parses_fenced_json() {
        let t = "Sure!\n```json\n{\"say\":\"Installing\",\"run\":\"npm i\",\"done\":false}\n```";
        assert_eq!(parse_reply(t), Some(("Installing".into(), Some("npm i".into()), false)));
        assert_eq!(parse_reply("{\"say\":\"All set\",\"run\":null}"), Some(("All set".into(), None, true)));
        assert_eq!(parse_reply("no json"), None);
    }

    fn cart_and_session(tag: &str) -> (std::path::PathBuf, Session) {
        let d = std::env::temp_dir().join(format!("dos-coop-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("README.md"), format!("# Tool\n## Quick start\nnpm i tool\n{}\n", "readme body line\n".repeat(400))).unwrap();
        std::fs::write(d.join("AGENTS.md"), format!("# Agents\n{}", "agents guide line\n".repeat(400))).unwrap();
        let play = super::super::autoplay::PlayInfo { kind: "Node.js".into(), guides: vec!["README.md".into(), "AGENTS.md".into()], setup_status: "done".into(), ..Default::default() };
        let s = Session {
            id: "t".into(),
            slug: "tool".into(),
            name: "Tool".into(),
            runtime: super::super::RuntimeKind::Podman,
            isolated: true,
            status: super::super::SessionStatus::Running,
            started_at: 0,
            expires_at: 0,
            no_timer: true,
            owner: super::super::BoxOwner::Miner,
            shared_cache: false,
            app_url: None,
            host_port: None,
            spec: super::super::SandboxSpec::default(),
            error: None,
            play,
        };
        (d, s)
    }

    #[test]
    fn lean_prompt_keeps_mine_rules_verbatim_and_sends_guides_once() {
        let (cart, s) = cart_and_session("lean");
        let full = system_prompt(&cart, &s, true);
        let first = system_prompt_lean(&cart, &s, true, true);
        let later = system_prompt_lean(&cart, &s, true, false);
        for p in [&first, &later] {
            assert!(p.contains(MINE_RULES), "MINE_RULES must be byte for byte");
            assert!(p.contains(REPLY_ONE_JSON));
            assert!(p.contains("Top of the repo: "));
            for n in 1..=6 {
                assert!(p.contains(&format!("\n{n}. ")), "play rule {n}");
            }
        }
        // Step 1 carries the README and guides exactly as v1 builds them.
        assert!(first.contains(&guides_text(&cart, &s)));
        assert!(full.contains(&guides_text(&cart, &s)));
        assert!(first.contains("readme body line") && first.contains("agents guide line"));
        // Later steps: a pointer, no docs.
        assert!(!later.contains("readme body line") && !later.contains("agents guide line"));
        assert!(later.contains("GUIDES: README.md, AGENTS.md were shown in full"));
        // Stable prefix: everything before the docs is the same on every step.
        let cut = first.find("\n===== README.md").unwrap();
        assert!(later.starts_with(&first[..cut]));
        assert!(later.len() * 3 < full.len(), "later lean steps are much smaller ({} vs {})", later.len(), full.len());
        // The play preamble is tighter than v1's.
        let v1_pre = full.find("Top of the repo").unwrap();
        let lean_pre = first.find("Top of the repo").unwrap();
        assert!(lean_pre < v1_pre);
        let _ = std::fs::remove_dir_all(&cart);
    }

    #[test]
    fn lean_history_clips_old_steps_and_keeps_the_newest_full() {
        let h: Vec<Turn> = (0..14).map(|i| Turn { command: format!("cat <<'X'\n{}\nX # {i}", "c".repeat(3000)), output: "o".repeat(6_000), code: Some(0), note: None }).collect();
        let u = user_prompt_lean("mine", &h);
        assert!(u.starts_with("GOAL: mine\n"));
        assert!(u.contains("2 earlier step(s) not shown"));
        assert!(!u.contains("STEP 2:"));
        assert!(u.contains("STEP 3:"));
        // newest: full command and the v1 output clip (6,000 < 8,000: whole)
        assert!(u.contains(&format!("{}\nX # 13", "c".repeat(3000))));
        assert!(u.contains(&"o".repeat(6_000)));
        // older ones: clipped to LEAN_OLD_CHARS
        assert!(!u.contains(&format!("{}\nX # 12", "c".repeat(3000))));
        assert!(u.len() < user_prompt("mine", &h).len());
        assert!(u.ends_with("JSON only."));
        assert_eq!(step_prompts(Path::new("/nonexistent"), &cart_and_session("sp").1, "g", &h, true, false).1, user_prompt("g", &h));
    }

    #[test]
    fn tools_prompt_has_rules_helpers_boundary_and_no_step_reply() {
        let (cart, s) = cart_and_session("tools");
        let p = system_prompt_tools(&cart, &s);
        assert!(p.contains(MINE_RULES));
        assert!(!p.contains("Reply with ONLY one JSON object: {\"say\": \"short message to the player\", \"run\""));
        assert!(p.contains("box_exec") && p.contains(HELPER_INDEX) && p.contains(TOOLS_RULES));
        let b = p.find(DYNAMIC_BOUNDARY).unwrap();
        assert!(p.find(MINE_RULES).unwrap() < b, "generic rules before the boundary");
        assert!(p.find("readme body line").unwrap() > b, "the cartridge's docs after it");
        let g = goal_prompt("Mine batch 1 of 2. Veins: x");
        assert!(g.starts_with("GOAL: Mine batch 1 of 2."));
        assert!(!g.contains("STEP"));
        let _ = std::fs::remove_dir_all(&cart);
    }

    #[test]
    fn box_exec_output_is_clipped_like_v1() {
        let big = "z".repeat(20_000);
        let t = exec_for_model(Some(3), &big, false);
        assert!(t.starts_with("exit 3\n"));
        assert_eq!(&t["exit 3\n".len()..], clip(&big, OUTPUT_CHARS));
        assert!(exec_for_model(None, "x", true).starts_with("timed out after 120 s"));
    }

    #[test]
    fn history_is_trimmed_and_outputs_clipped() {
        let h: Vec<Turn> = (0..12)
            .map(|i| Turn { command: format!("echo {i}"), output: "x".repeat(20_000), code: Some(0), note: None })
            .collect();
        let u = user_prompt("make a video", &h);
        assert!(u.contains("4 earlier step(s) not shown"));
        assert!(u.contains("STEP 12: $ echo 11"));
        assert!(!u.contains("STEP 4:"));
        assert!(u.contains("[cut]"));
    }
}
