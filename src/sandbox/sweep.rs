//! TEMPORARY: SHARED-FLAG SWEEP (REPLAY `shared_flag_sweep`, off by default).
//!
//! This stage is temporary: it exists only until mining is tuned, then it is
//! removed.
//!
//! Some flags are taken by most of a program's commands (its global output
//! options, for instance). An earlier run spent model calls on them command by command.
//! The sweep proves them with no model: for a command whose flag item is
//! open, it takes a skill that already PASSES and calls that command, records
//! the skill's own call in its verify run, and replays that call once per
//! shared flag (the flag added). SkillBridge's normal verify run of the skill
//! is what proves it (or not); the sweep never writes a status.
//!
//! Universal: the shared flags are found by counting each flag across the
//! commands of the saved surface (no flag names, programs or cartridges are
//! named here). A flag needs a value the help gives (a choice list, or a
//! count) or none at all; anything else is left to the gap veins.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::sandbox::coverage::{self as cov, Surface};

/// The script the sweep writes into a skill.
pub const SWEEP_SH: &str = "sweep.sh";
/// Where the sweep keeps each skill as it was before it was touched.
pub const BEFORE_DIR: &str = "sweep-before";
/// Rungs before the sweep gives a skill up (restored and re-proved).
pub const MAX_RUNGS: u8 = 3;
/// Most replays one skill's verify carries.
pub const MAX_REPLAYS: usize = 13;
/// Most skills the sweep stages per pass.
pub const PER_PASS: usize = 120;
/// Default share of a program's commands a flag must appear in.
pub const DEFAULT_SHARE: f64 = 0.5;
/// A program needs at least this many commands for any flag to be "shared".
const MIN_COMMANDS: usize = 4;
/// SkillBridge's verify cap (seconds) the replays must fit in, with room.
const VERIFY_BUDGET_MS: u64 = super::VERIFY_SECS * 1000 * 8 / 10;

const TPL: &str = include_str!("sweep.tpl.sh");

/// One skill the sweep staged (kept in `<slug>.mastery.json` of the shadow).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct SweepRec {
    /// The command id it replays (`<bin> <command>`).
    pub cmd: String,
    /// wet | dry
    pub side: String,
    /// The replays now staged: `--flag` or `--flag value`.
    pub specs: Vec<String>,
    pub rung: u8,
    /// staged | kept | given-up | untested
    pub state: String,
}

/// The sweep's state in the shadow (absent when the sweep never ran).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct SweepState {
    pub skills: BTreeMap<String, SweepRec>,
    /// `<side>:<cmd> <flag>` whose replay failed: left to the gap veins.
    #[serde(default)]
    pub failed: BTreeSet<String>,
}

impl SweepState {
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty() && self.failed.is_empty()
    }
}

/// The flags most commands of each program take: bin -> flags. A flag is
/// shared when at least `share` of the bin's scanned commands list it.
pub fn shared_flags(s: &Surface, share: f64) -> BTreeMap<String, BTreeSet<String>> {
    let mut per_bin: BTreeMap<String, (usize, BTreeMap<String, usize>)> = BTreeMap::new();
    for (id, help) in &s.command_help {
        let Some((bin, _)) = id.split_once(' ') else { continue };
        let e = per_bin.entry(bin.to_string()).or_default();
        e.0 += 1;
        for f in cov::flags(help) {
            *e.1.entry(f).or_default() += 1;
        }
    }
    let share = if share.is_finite() && share > 0.0 { share.min(1.0) } else { DEFAULT_SHARE };
    let mut out = BTreeMap::new();
    for (bin, (n, counts)) in per_bin {
        if n < MIN_COMMANDS {
            continue;
        }
        let need = ((n as f64) * share).ceil() as usize;
        let set: BTreeSet<String> = counts.into_iter().filter(|(_, c)| *c >= need.max(2)).map(|(f, _)| f).collect();
        if !set.is_empty() {
            out.insert(bin, set);
        }
    }
    out
}

/// What one replay adds for `flag`, from the command's own help row:
/// Some(`--flag`) for a flag that takes no value, Some(`--flag v`) when the
/// help gives a choice list (its stated default, else the first choice) or a
/// count, None when the value can't be known (left to the gap veins).
pub fn spec_for(help: &str, flag: &str) -> Option<String> {
    for l in help.lines() {
        let t = l.trim_start();
        if !t.starts_with('-') || l.len() == t.len() {
            continue;
        }
        // The option part ends at the first run of two spaces (the description).
        let (opt, desc) = match t.find("  ") {
            Some(i) => (&t[..i], t[i..].trim()),
            None => (t, ""),
        };
        let Some(pos) = find_token(opt, flag) else { continue };
        let after = &opt[pos + flag.len()..];
        let Some(a) = after.find('<') else { return Some(flag.to_string()) };
        if after[..a].contains('[') {
            // An optional value (`--x [v]`): the flag alone.
            return Some(flag.to_string());
        }
        let b = after[a..].find('>')? + a;
        let inner = after[a + 1..b].trim();
        if inner.contains('|') {
            let choices: Vec<&str> = inner.split('|').map(str::trim).filter(|c| !c.is_empty()).collect();
            let d = desc.to_lowercase();
            let pick = choices
                .iter()
                .find(|c| {
                    let c = c.to_lowercase();
                    [format!("default: {c}"), format!("(default {c})"), format!("defaults to {c}"), format!("default {c}"), format!("omit for {c}")].iter().any(|p| d.contains(p.as_str()))
                })
                .or(choices.first())?;
            if !pick.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
                return None;
            }
            return Some(format!("{flag} {pick}"));
        }
        let name = inner.to_lowercase();
        let count = ["n", "num", "number", "count", "int", "integer", "tokens", "bytes", "size", "limit", "ms", "seconds", "secs", "depth", "max"];
        if count.contains(&name.as_str()) || name.ends_with("-count") || name.ends_with("_count") {
            return Some(format!("{flag} 1"));
        }
        return None;
    }
    None
}

fn find_token(hay: &str, needle: &str) -> Option<usize> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut from = 0;
    while let Some(i) = hay[from..].find(needle) {
        let a = from + i;
        let b = a + needle.len();
        if hay[..a].chars().next_back().is_none_or(|c| !word(c)) && hay[b..].chars().next().is_none_or(|c| !word(c)) {
            return Some(a);
        }
        from = a + 1;
        while !hay.is_char_boundary(from) {
            from += 1;
        }
    }
    None
}

/// How many replays fit in a skill's verify, from how long it last took.
pub fn replays_for(verify_ms: u64) -> usize {
    let per = verify_ms.max(1000);
    if verify_ms >= VERIFY_BUDGET_MS {
        return 0;
    }
    (((VERIFY_BUDGET_MS - verify_ms) / per) as usize).min(MAX_REPLAYS)
}

/// The shell variable a script may hold the program in (`FOO_BAR` for `foo-bar`).
fn bin_var(bin: &str) -> String {
    bin.to_uppercase().replace('-', "_")
}

/// scripts/sweep.sh for one command and its replays.
pub fn sweep_sh(bin: &str, specs: &[String], verify_ms: u64) -> String {
    let secs = (verify_ms.max(1000) * 3 / 1000).clamp(10, super::VERIFY_SECS);
    let list: Vec<String> = specs.iter().map(|s| format!("'{}'", s.replace('\'', ""))).collect();
    TPL.replace("#@@FLAGLIST@@", &format!("#                               {}", specs.join(", ")))
        .replace("@@SPECS@@", &list.join(" "))
        .replace("@@SECS@@", &secs.to_string())
        .replace("@@BIN@@", bin)
}

/// The skill's verify.sh with the sweep around it: record its calls first,
/// replay them at the end (before a final `exit 0`). None when the script
/// has no `set -euo pipefail` line to anchor on.
pub fn wrap_verify(v: &str, bin: &str, cmd: &str) -> Option<String> {
    let anchor = "set -euo pipefail\n";
    let i = v.find(anchor)? + anchor.len();
    let var = bin_var(bin);
    let via_var = if v.contains(&format!("{var}=${{{var}:-")) { format!("export {var}={bin}\n") } else { String::new() };
    let head = format!("# Shared flags (TEMPORARY sweep): record this skill's own calls; scripts/sweep.sh replays them below with each shared flag.\nSWEEP_SH=\"$(cd \"$(dirname \"$0\")\" && pwd)/{SWEEP_SH}\"; SWEEP_DIR=$(mktemp -d)\nbash \"$SWEEP_SH\" --shim \"$SWEEP_DIR\"; export PATH=\"$SWEEP_DIR:$PATH\"\n{via_var}");
    let words = cmd.split_once(' ').map(|x| x.1).unwrap_or(cmd);
    let tail = format!("bash \"$SWEEP_SH\" replay '{}' \"$SWEEP_DIR\"\nrm -rf \"$SWEEP_DIR\"\n", words.replace('\'', ""));
    let mut body = v[i..].trim_end_matches('\n').to_string();
    let mut end = String::new();
    if let Some(last) = body.lines().last() {
        if last.trim() == "exit 0" {
            end = format!("{last}\n");
            let cut = body.len() - last.len();
            body = body[..cut].trim_end_matches('\n').to_string();
        }
    }
    Some(format!("{}{head}{body}\n{tail}{end}", &v[..i]))
}

/// The SKILL.md section naming the swept flags on the skill's own call.
pub fn section(usage: &str, specs: &[String]) -> String {
    let mut out = vec![
        String::new(),
        "## Shared flags (scripts/sweep.sh)".to_string(),
        "These flags work on this skill's call as well. `scripts/verify.sh` records the call it makes and `scripts/sweep.sh` replays it once per flag and checks it still succeeds:".to_string(),
        "```bash".to_string(),
    ];
    for s in specs {
        out.push(format!("{usage} {s}"));
    }
    out.push("```".to_string());
    out.join("\n") + "\n"
}

/// The line a verify log holds when every replay passed.
pub fn ok_line(cmd: &str) -> String {
    format!("SWEEP OK: {cmd}")
}

/// The replays a verify log reports as failed.
pub fn failed_specs(vlog: &str) -> Vec<String> {
    let mut v: Vec<String> = vlog.lines().filter_map(|l| l.trim().strip_prefix("sweep FAIL: ")).map(|s| s.trim().to_string()).collect();
    v.dedup();
    v
}

/// The flag of a replay spec (`--flag value` -> `--flag`).
pub fn flag_of(spec: &str) -> &str {
    spec.split_whitespace().next().unwrap_or(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface(cmds: &[(&str, &str)]) -> Surface {
        Surface { slug: "x".into(), command_help: cmds.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(), ..Default::default() }
    }

    const GLOBAL: &str = "Global Options:\n  --json                 JSON output\n  --format <a|b|c>       Output format (default b)\n  --limit <n>            Limit\n  --keys <keys>          Keys\n  --quiet, --silent      Less\n";

    #[test]
    fn shared_flags_are_counted_across_commands_not_named() {
        let own = |f: &str| format!("Usage: tool x\n  {f} <path>  Own\n{GLOBAL}");
        let s = surface(&[("tool a", &own("--a1")), ("tool b", &own("--b1")), ("tool c", &own("--c1")), ("tool d", &own("--d1")), ("tool e", "Usage: tool e\n  --only-e  E\n"), ("two x", GLOBAL), ("two y", GLOBAL)]);
        let sh = shared_flags(&s, 0.5);
        let tool = &sh["tool"];
        for f in ["--json", "--format", "--limit", "--keys", "--quiet", "--silent"] {
            assert!(tool.contains(f), "{f}");
        }
        assert!(!tool.contains("--a1") && !tool.contains("--only-e"));
        // a program with too few commands has no shared flags
        assert!(!sh.contains_key("two"));
        // a higher share keeps out flags fewer commands take
        assert!(!shared_flags(&s, 0.9).contains_key("tool"));
    }

    #[test]
    fn replay_values_come_from_the_help_or_the_flag_is_left_alone() {
        assert_eq!(spec_for(GLOBAL, "--json").as_deref(), Some("--json"));
        assert_eq!(spec_for(GLOBAL, "--format").as_deref(), Some("--format b"));
        assert_eq!(spec_for("  --format <x|y>  Output format\n", "--format").as_deref(), Some("--format x"));
        assert_eq!(spec_for(GLOBAL, "--limit").as_deref(), Some("--limit 1"));
        assert_eq!(spec_for(GLOBAL, "--keys"), None);
        assert_eq!(spec_for(GLOBAL, "--quiet").as_deref(), Some("--quiet"));
        assert_eq!(spec_for(GLOBAL, "--silent").as_deref(), Some("--silent"));
        assert_eq!(spec_for(GLOBAL, "--absent"), None);
        assert_eq!(spec_for("  --opt [v]  Optional value\n", "--opt").as_deref(), Some("--opt"));
    }

    #[test]
    fn the_sweep_script_replays_the_skills_own_call() {
        // End to end with bash: a stand-in program, a passing verify.sh, the
        // sweep around it; good flags pass, a refused flag fails the verify.
        if std::process::Command::new("bash").arg("-c").arg("true").status().map(|s| !s.success()).unwrap_or(true) {
            return;
        }
        let d = std::env::temp_dir().join(format!("dos-sweep-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        std::fs::create_dir_all(d.join("skill/scripts")).unwrap();
        let tool = "#!/usr/bin/env bash\n[ \"$1\" = sub ] || exit 3; shift\nout=\"\"; while [ $# -gt 0 ]; do case $1 in --out) out=$2; shift;; --bad) exit 2;; --format) [ \"$2\" = b ] || exit 2; shift;; --limit) shift;; --json) ;; *) in=$1;; esac; shift; done\n[ -f \"$in\" ] || exit 1\nif [ -n \"$out\" ]; then [ -e \"$out\" ] && exit 4; cat \"$in\" > \"$out\"; fi\necho ok\n";
        std::fs::write(d.join("bin/tool"), tool).unwrap();
        let _ = std::process::Command::new("chmod").arg("+x").arg(d.join("bin/tool")).status();
        let v = "#!/usr/bin/env bash\nset -euo pipefail\ncd \"$(mktemp -d)\"; printf 'x\\n' > in.txt\ntool sub in.txt --out o.txt\ngrep -q x o.txt\nexit 0\n";
        std::fs::write(d.join("skill/scripts/verify.sh"), wrap_verify(v, "tool", "tool sub").unwrap()).unwrap();
        let run = |specs: &[&str]| -> (bool, String) {
            let specs: Vec<String> = specs.iter().map(|x| x.to_string()).collect();
            std::fs::write(d.join("skill/scripts").join(SWEEP_SH), sweep_sh("tool", &specs, 1000)).unwrap();
            let path = format!("{}:{}", d.join("bin").display(), std::env::var("PATH").unwrap_or_default());
            let o = std::process::Command::new("bash").arg(d.join("skill/scripts/verify.sh")).env("PATH", path).output().unwrap();
            (o.status.success(), String::from_utf8_lossy(&o.stdout).to_string())
        };
        let (ok, out) = run(&["--json", "--format b", "--limit 1"]);
        assert!(ok && out.contains(&ok_line("tool sub")), "{out}");
        let (ok, out) = run(&["--json", "--bad"]);
        assert!(!ok && !out.contains("SWEEP OK"));
        assert_eq!(failed_specs(&out), vec!["--bad".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn replays_fit_the_verify_cap() {
        assert_eq!(replays_for(0), MAX_REPLAYS);
        assert_eq!(replays_for(20_000), 3);
        assert_eq!(replays_for(VERIFY_BUDGET_MS), 0);
        assert!(replays_for(5_000) >= 10);
    }

    #[test]
    fn the_wrapped_verify_records_then_replays_before_a_final_exit() {
        let v = "#!/usr/bin/env bash\nset -euo pipefail\nTOOL=${TOOL:-x}\nbash run.sh a\nexit 0\n";
        let w = wrap_verify(v, "tool", "tool sub").unwrap();
        let rec = w.find("--shim").unwrap();
        let body = w.find("bash run.sh a").unwrap();
        let rep = w.find("replay 'sub'").unwrap();
        assert!(rec < body && body < rep && rep < w.rfind("exit 0").unwrap());
        assert!(w.contains("export TOOL=tool"));
        assert_eq!(wrap_verify("#!/bin/sh\necho hi\n", "tool", "tool sub"), None);
        let sh = sweep_sh("tool", &["--json".into(), "--format b".into()], 2000);
        assert!(sh.contains("SPECS=('--json' '--format b')") && sh.contains("command -v tool") && !sh.contains("@@"));
        assert!(sh.contains("timeout 10") && sh.contains("TEMPORARY"));
        let sec = section("tool sub <in>", &["--json".into()]);
        assert!(sec.contains("tool sub <in> --json"));
        assert_eq!(failed_specs("sweep ok: --json\nsweep FAIL: --format b\nsweep: x\n"), vec!["--format b".to_string()]);
        assert_eq!(flag_of("--format b"), "--format");
    }
}
