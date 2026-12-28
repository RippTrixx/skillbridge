//! COVERAGE: how much of a program its skills cover, as a number.
//!
//! A SCAN in the cartridge's box records the program's surface once:
//! every installed command's `--help`, each listed command's own `--help`
//! (its flags), and the files the prospector finds (shipped skills, docs,
//! playbooks, examples, MCP configs, guides, the README). It is saved as
//! `.skill-library/reports/<slug>.surface.json`.
//!
//! The SCORE is then worked out from that surface and the library, with no
//! box and no model: every surface item is mapped to the wet skills and dry
//! skills that cover it, and to whether any of those is proven.
//! - command: a skill's text names `<bin> <command>` (whole word).
//! - flag: a skill that covers the command also names the flag.
//! - file (docs, playbook, example, mcp, guide, readme): a skill came from
//!   that vein or names the path; a dry skill also covers it through the
//!   wet skills it was derived from.
//! - shipped skill: wet by itself; dry when a dry skill is derived from it.
//!
//! Covered = at least one wet and one dry skill. Proven = both have a
//! proven (or shipped) skill among them.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::miner::{self, Vein};
use super::probe::{self, Evidence, ProbeBlock, ProbeItem};

const REPORTS: &str = "reports";
/// Most listed commands whose own help a scan reads, and per exec.
pub const MAX_CMD_SCAN: usize = 400;
pub const CMD_SCAN_CHUNK: usize = 12;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Surface {
    pub slug: String,
    pub scanned_ms: u64,
    /// The top-level scan (`@@BIN` / `@@GEAR` sections).
    pub help: String,
    /// `<bin> <command>` -> that command's own `--help`.
    pub command_help: Vec<(String, String)>,
    pub veins: Vec<Vein>,
    /// Probe stage only (absent otherwise): probe items with evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeBlock>,
    /// Flag veins (absent otherwise): the flag groups of each command that
    /// lists no subcommands but at least FLAG_VEIN_MIN flags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flag_groups: Vec<FlagGroup>,
}

// ------------------------------------------------------------------ flag veins

/// A command with no subcommands and at least this many flags gets its flags
/// grouped into veins (the engine's command veins only come from listed
/// subcommands, so such a CLI was one `help:` vein).
pub const FLAG_VEIN_MIN: usize = 8;
/// Most groups one command's flags may be split into.
pub const FLAG_GROUPS_MAX: usize = 16;
/// The in-order fallback's group size (when the model's grouping fails).
pub const FLAG_FALLBACK_CHUNK: usize = 8;
/// The vein kind of one flag group.
pub const FLAG_VEIN_KIND: &str = "flags";

/// One group of a subcommand-less command's flags; one wet vein.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct FlagGroup {
    pub bin: String,
    pub name: String,
    /// Unique per bin; the vein path is `flags:<bin>/<slug>`.
    pub slug: String,
    pub flags: Vec<String>,
    /// headings | model | in-order
    pub source: String,
}

impl FlagGroup {
    pub fn vein_path(&self) -> String {
        format!("flags:{}/{}", self.bin, self.slug)
    }
    pub fn vein(&self) -> Vein {
        Vein {
            kind: FLAG_VEIN_KIND.into(),
            path: self.vein_path(),
            title: format!("`{}` flags, {}: {}. `{}` lists no subcommands; mine the skills that run `{}` with these flags in the box", self.bin, self.name, self.flags.join(", "), self.bin, self.bin),
        }
    }
}

/// Commands of the top-level scan that list no subcommands but at least
/// FLAG_VEIN_MIN flags: (bin, its help, its flags in help order).
pub fn flag_cmds(help: &str) -> Vec<(String, String, Vec<String>)> {
    let mut out: Vec<(String, String, Vec<String>)> = vec![];
    for b in help.lines().filter_map(|l| l.strip_prefix("@@BIN ")).map(|b| b.trim().to_string()) {
        if out.iter().any(|(x, _, _)| *x == b) {
            continue;
        }
        let sec = section(help, &b);
        let fl = flags(&sec);
        if fl.len() >= FLAG_VEIN_MIN && miner::parse_help_commands(&sec).is_empty() {
            out.push((b, sec, fl));
        }
    }
    out
}

/// Every flag in exactly one group, no unknown flag, no empty or unnamed
/// group, 2..=max groups.
pub fn validate_flag_groups(all: &[String], groups: &[(String, Vec<String>)], max: usize) -> std::result::Result<(), String> {
    if groups.len() < 2 || groups.len() > max {
        return Err(format!("{} groups (want 2 to {max})", groups.len()));
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (n, fs) in groups {
        if n.trim().is_empty() || fs.is_empty() {
            return Err("an empty or unnamed group".into());
        }
        for f in fs {
            if !all.contains(f) {
                return Err(format!("unknown flag {f}"));
            }
            *seen.entry(f.as_str()).or_default() += 1;
        }
    }
    if let Some((f, _)) = seen.iter().find(|(_, n)| **n > 1) {
        return Err(format!("{f} is in more than one group"));
    }
    let missing: Vec<&str> = all.iter().map(String::as_str).filter(|f| !seen.contains_key(f)).collect();
    if !missing.is_empty() {
        return Err(format!("{} flag(s) in no group ({})", missing.len(), missing.iter().take(5).copied().collect::<Vec<_>>().join(", ")));
    }
    Ok(())
}

fn slug_of(name: &str) -> String {
    let mut s = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c);
        } else if !s.ends_with('-') && !s.is_empty() {
            s.push('-');
        }
    }
    let s: String = s.trim_end_matches('-').chars().take(40).collect();
    if s.is_empty() {
        "group".into()
    } else {
        s.trim_end_matches('-').to_string()
    }
}

/// Named groups -> FlagGroups with unique slugs, flags in help order.
pub fn make_flag_groups(bin: &str, all: &[String], groups: Vec<(String, Vec<String>)>, source: &str) -> Vec<FlagGroup> {
    let mut out: Vec<FlagGroup> = vec![];
    for (name, fs) in groups {
        let base = slug_of(&name);
        let mut slug = base.clone();
        let mut i = 2;
        while out.iter().any(|g| g.slug == slug) {
            slug = format!("{base}-{i}");
            i += 1;
        }
        let flags: Vec<String> = all.iter().filter(|f| fs.contains(f)).cloned().collect();
        out.push(FlagGroup { bin: bin.into(), name: name.trim().to_string(), slug, flags, source: source.into() });
    }
    out
}

/// The help's own section headings (`Model options:` ... `Output:`): each
/// flag row goes to the heading above it. None unless at least two headings
/// hold flags and every flag sits under one.
pub fn heading_flag_groups(bin: &str, help: &str) -> Option<Vec<FlagGroup>> {
    let all = flags(help);
    let mut groups: Vec<(String, Vec<String>)> = vec![];
    let mut cur: Option<String> = None;
    for l in help.lines() {
        let t = l.trim();
        if t.is_empty() {
            continue;
        }
        if !(l.starts_with(' ') || l.starts_with('\t')) {
            let h = t.trim_end_matches(':').trim();
            cur = (t.ends_with(':') && !h.is_empty() && h.len() < 60 && !h.to_lowercase().starts_with("usage")).then(|| h.to_string());
            continue;
        }
        if !t.starts_with('-') {
            continue;
        }
        let Some(h) = &cur else { continue };
        for f in flags(l) {
            if groups.iter().any(|(_, fs)| fs.contains(&f)) {
                continue;
            }
            match groups.iter_mut().find(|(n, _)| n == h) {
                Some(g) => g.1.push(f),
                None => groups.push((h.clone(), vec![f])),
            }
        }
    }
    validate_flag_groups(&all, &groups, usize::MAX).ok()?;
    Some(make_flag_groups(bin, &all, groups, "headings"))
}

/// The one model call's prompt: group these flags, JSON only.
pub fn flag_group_prompt(bin: &str, help: &str, all: &[String]) -> String {
    let h: String = help.chars().take(16_000).collect();
    format!(
        "`{bin}` is a command-line program with no subcommands and {} flags. Group ALL of its flags into 4 to 10 groups of related flags, by what a user does with them (for example: input and loading, optimization, output and export). Every flag below must appear in exactly one group; use the flags exactly as written; add no other flag.\n\nFlags: {}\n\nIts --help:\n```\n{h}\n```\n\nReply with JSON only, no prose: {{\"groups\": [{{\"name\": \"short group name\", \"flags\": [\"--flag\", ...]}}, ...]}}",
        all.len(),
        all.join(" ")
    )
}

/// The model's reply -> validated groups (never repaired: an invalid
/// grouping is an error and the caller falls back).
pub fn parse_flag_groups(reply: &str, bin: &str, all: &[String]) -> std::result::Result<Vec<FlagGroup>, String> {
    let (Some(a), Some(b)) = (reply.find('{'), reply.rfind('}')) else { return Err("no JSON object in the reply".into()) };
    if b < a {
        return Err("no JSON object in the reply".into());
    }
    let v: serde_json::Value = serde_json::from_str(&reply[a..=b]).map_err(|e| format!("the reply is not JSON ({e})"))?;
    let arr = v.get("groups").and_then(|g| g.as_array()).ok_or("no `groups` array")?;
    let mut groups: Vec<(String, Vec<String>)> = vec![];
    for g in arr {
        let name = g.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
        let fs: Vec<String> = g.get("flags").and_then(|f| f.as_array()).map(|f| f.iter().filter_map(|x| x.as_str()).map(|x| x.trim().to_string()).collect()).unwrap_or_default();
        groups.push((name, fs));
    }
    validate_flag_groups(all, &groups, FLAG_GROUPS_MAX)?;
    Ok(make_flag_groups(bin, all, groups, "model"))
}

/// Fallback when the model's grouping fails: the flags in help order,
/// FLAG_FALLBACK_CHUNK per group.
pub fn in_order_flag_groups(bin: &str, all: &[String]) -> Vec<FlagGroup> {
    let groups: Vec<(String, Vec<String>)> = all.chunks(FLAG_FALLBACK_CHUNK).enumerate().map(|(i, c)| (format!("flags {}-{}", i * FLAG_FALLBACK_CHUNK + 1, i * FLAG_FALLBACK_CHUNK + c.len()), c.to_vec())).collect();
    make_flag_groups(bin, all, groups, "in-order")
}

/// A wet skill text already covers this group: it names the command and
/// every one of its flags.
pub fn flag_group_covered(g: &FlagGroup, wet_text: &str) -> bool {
    has_token(wet_text, &g.bin) && g.flags.iter().all(|f| has_token(wet_text, f))
}

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct Item {
    /// command | flag | file | shipped
    pub kind: String,
    pub id: String,
    pub title: String,
    pub wet: Vec<String>,
    pub dry: Vec<String>,
    pub proven: bool,
    /// Gap loop only (absent otherwise): `unreachable` or `not-cartridge`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retired: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retire_reason: Option<String>,
    /// Probe stage only (absent otherwise): `scan` (the help scan's items) or `probe`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct Group {
    pub kind: String,
    pub total: usize,
    pub wet: usize,
    pub dry: usize,
    pub both: usize,
    pub proven: usize,
    /// Gap loop only (absent otherwise): not proven and not retired.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreachable: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_cartridge: Option<usize>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct Coverage {
    pub slug: String,
    pub scanned_ms: u64,
    /// False until a SCAN has recorded the surface.
    pub scanned: bool,
    pub total: usize,
    /// % of items with at least one wet and one dry skill.
    pub score: f64,
    /// % of items whose wet and dry cover includes a proven skill each.
    pub proven_score: f64,
    pub groups: Vec<Group>,
    /// Items missing wet or dry, commands first.
    pub gaps: Vec<Item>,
    pub items: Vec<Item>,
    /// Gap loop only (absent otherwise): open gaps (not proven, not retired).
    /// Retired items stay in `total` (the denominator is unchanged).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreachable: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_cartridge: Option<usize>,
    /// Probe stage only (absent otherwise): the score over the help scan's
    /// items alone (the v3 score), so it stays comparable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score_v3: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proven_score_v3: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_v3: Option<usize>,
    /// Weak probe evidence: reported, never scored.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<ProbeItem>,
    /// Probe items a later probe no longer saw (kept in the denominator).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stale: Vec<String>,
}

fn reports(root: &Path) -> std::path::PathBuf {
    root.join(miner::lib_dir()).join(REPORTS)
}

pub fn save_surface(root: &Path, s: &Surface) -> std::io::Result<()> {
    std::fs::create_dir_all(reports(root))?;
    std::fs::write(reports(root).join(format!("{}.surface.json", s.slug)), serde_json::to_string(s).unwrap_or_default())
}

pub fn load_surface(root: &Path, slug: &str) -> Option<Surface> {
    serde_json::from_str(&std::fs::read_to_string(reports(root).join(format!("{slug}.surface.json"))).ok()?).ok()
}

/// Script for one chunk of listed commands: each one's own `--help`.
pub fn command_help_script(cmds: &[(String, String)]) -> String {
    let mut s = String::new();
    for (bin, c) in cmds {
        if !ok_word(bin) || !c.split(' ').all(|w| !w.is_empty() && w.chars().all(|x| x.is_ascii_alphanumeric() || "-_:".contains(x))) {
            continue;
        }
        s.push_str(&format!("echo '@@CMD {bin} {c}'; timeout 8 {bin} {c} --help 2>&1 | head -160; "));
    }
    s.push_str("true");
    s
}

fn ok_word(w: &str) -> bool {
    !w.is_empty() && w.len() < 64 && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn parse_command_help(out: &str) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = vec![];
    for l in out.lines() {
        if let Some(k) = l.strip_prefix("@@CMD ") {
            v.push((k.trim().to_string(), String::new()));
        } else if let Some(last) = v.last_mut() {
            last.1.push_str(l);
            last.1.push('\n');
        }
    }
    v
}

/// Listed commands per bin, from the top-level scan.
pub fn listed_commands(help: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    for v in miner::help_veins(help) {
        if v.kind == "command" {
            if let Some((b, c)) = v.path.split_once(' ') {
                out.push((b.to_string(), c.to_string()));
            }
        }
    }
    out.truncate(MAX_CMD_SCAN);
    out
}

/// Gap loop only: the next level, for listed commands whose own help lists
/// subcommands (`rea mcp` -> `rea mcp add`). `scanned` is the first level's
/// (key, help); at most `cap` minus the first level's count in all.
pub fn nested_commands(scanned: &[(String, String)], cap: usize) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    let room = cap.saturating_sub(scanned.len());
    for (k, h) in scanned {
        let Some((bin, c)) = k.split_once(' ') else { continue };
        if c.contains(' ') {
            continue;
        }
        for (sub, _) in miner::parse_help_commands(h) {
            let key = format!("{c} {sub}");
            if sub != c && !scanned.iter().any(|(x, _)| x == &format!("{bin} {key}")) && !out.iter().any(|(b, x)| b == bin && x == &key) && out.len() < room {
                out.push((bin.to_string(), key));
            }
        }
    }
    out
}

/// Gap loop only: keep the nested helps that are really the subcommand's
/// (a program that ignores an unknown subcommand prints the parent's help).
pub fn keep_nested(parent: &[(String, String)], nested: Vec<(String, String)>) -> Vec<(String, String)> {
    nested
        .into_iter()
        .filter(|(k, h)| {
            let p = k.rsplit_once(' ').map(|x| x.0).unwrap_or("");
            !h.trim().is_empty() && parent.iter().find(|(x, _)| x == p).is_none_or(|(_, ph)| ph.trim() != h.trim())
        })
        .collect()
}

/// Long flags a command's help lists on option rows (`  -o, --output <dir>`).
pub fn flags(help: &str) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    for l in help.lines() {
        let t = l.trim_start();
        if !t.starts_with('-') || l.len() == t.len() {
            continue;
        }
        for w in t.split(|c: char| c.is_whitespace() || c == ',' || c == '=' || c == '[' || c == '<') {
            if let Some(n) = w.strip_prefix("--") {
                let ok = n.len() > 1 && n.chars().next().is_some_and(|c| c.is_ascii_lowercase()) && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
                let f = format!("--{n}");
                if ok && !["--help", "--version"].contains(&f.as_str()) && !v.contains(&f) {
                    v.push(f);
                }
            }
        }
    }
    v
}

/// `needle` in `hay` as a whole token (not part of a longer word).
pub fn has_token(hay: &str, needle: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut from = 0;
    while let Some(i) = hay[from..].find(needle) {
        let a = from + i;
        let b = a + needle.len();
        let before = hay[..a].chars().next_back().is_none_or(|c| !word(c));
        let after = hay[b..].chars().next().is_none_or(|c| !word(c));
        if before && after {
            return true;
        }
        from = a + 1;
        while !hay.is_char_boundary(from) {
            from += 1;
        }
    }
    false
}

struct Sk {
    name: String,
    dry: bool,
    proven: bool,
    vein: String,
    wet: Vec<String>,
    text: String,
}

fn skill_text(dir: &Path) -> String {
    let mut t = String::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let n = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if !n.starts_with("before-F") {
                    stack.push(p);
                }
            } else if e.metadata().map(|m| m.len() < 2_000_000).unwrap_or(false) {
                if let Ok(x) = std::fs::read_to_string(&p) {
                    // The verify run's frozen script (scripts byproduct) never counts.
                    if x.contains(probe::BYPRODUCT_TAG) && probe::byproduct_valid(&x) {
                        continue;
                    }
                    t.push_str(&x);
                    t.push('\n');
                }
            }
        }
    }
    t
}

/// The score for one cartridge, from its saved surface and the library.
pub fn compute(root: &Path, slug: &str) -> Coverage {
    let Some(s) = load_surface(root, slug) else {
        return Coverage { slug: slug.into(), ..Default::default() };
    };
    let lib = root.join(miner::lib_dir()).join("skills");
    let sks: Vec<Sk> = miner::library(root)
        .into_iter()
        .filter(|k| k.slug == slug && k.status != "fail")
        .map(|k| Sk { text: skill_text(&lib.join(&k.name)), dry: k.kind == "dry", proven: k.status == "pass" || k.status == "shipped", vein: k.vein, wet: k.wet, name: k.name })
        .collect();
    score(&s, &sks)
}

fn score(s: &Surface, sks: &[Sk]) -> Coverage {
    let by_name: HashMap<&str, &Sk> = sks.iter().map(|k| (k.name.as_str(), k)).collect();
    let mut items: Vec<Item> = vec![];
    let fill = |kind: &str, id: String, title: String, hit: &dyn Fn(&Sk) -> bool| -> Item {
        let wet: Vec<&Sk> = sks.iter().filter(|k| !k.dry && hit(k)).collect();
        let mut dry: Vec<&Sk> = sks.iter().filter(|k| k.dry && hit(k)).collect();
        if kind == "file" || kind == "shipped" {
            // A dry skill derived from a wet skill that covers it.
            let extra: Vec<&Sk> = sks.iter().filter(|k| k.dry && !dry.iter().any(|d| d.name == k.name) && k.wet.iter().any(|w| wet.iter().any(|x| &x.name == w))).collect();
            dry.extend(extra);
        }
        let proven = wet.iter().any(|k| k.proven) && dry.iter().any(|k| k.proven);
        Item { kind: kind.into(), id, title, wet: wet.iter().map(|k| k.name.clone()).collect(), dry: dry.iter().map(|k| k.name.clone()).collect(), proven, ..Default::default() }
    };
    let help_of: HashMap<&str, &str> = s.command_help.iter().map(|(k, h)| (k.as_str(), h.as_str())).collect();
    for (bin, c) in listed_commands(&s.help) {
        let id = format!("{bin} {c}");
        let desc = miner::parse_help_commands(&section(&s.help, &bin)).into_iter().find(|(n, _)| n == &c).map(|(_, d)| d).unwrap_or_default();
        let cmd_hit = |k: &Sk| has_token(&k.text, &id);
        items.push(fill("command", id.clone(), desc, &cmd_hit));
        for f in flags(help_of.get(id.as_str()).copied().unwrap_or("")) {
            let hit = |k: &Sk| has_token(&k.text, &id) && has_token(&k.text, &f);
            items.push(fill("flag", format!("{id} {f}"), String::new(), &hit));
        }
        // Nested level (gap loop scans only; a surface without it adds nothing).
        let parent_help = help_of.get(id.as_str()).copied().unwrap_or("");
        for (nk, nh) in s.command_help.iter().filter(|(k, _)| k.strip_prefix(id.as_str()).and_then(|r| r.strip_prefix(' ')).is_some_and(|r| !r.is_empty() && !r.contains(' '))) {
            let sub = &nk[id.len() + 1..];
            let ndesc = miner::parse_help_commands(parent_help).into_iter().find(|(n, _)| n == sub).map(|(_, d)| d).unwrap_or_default();
            let nhit = |k: &Sk| has_token(&k.text, nk);
            items.push(fill("command", nk.clone(), ndesc, &nhit));
            for f in flags(nh) {
                let hit = |k: &Sk| has_token(&k.text, nk) && has_token(&k.text, &f);
                items.push(fill("flag", format!("{nk} {f}"), String::new(), &hit));
            }
        }
    }
    // Flag veins: each grouped flag of a subcommand-less command is an item
    // (`<bin> --flag`), covered when a skill names the command and the flag.
    for g in &s.flag_groups {
        for f in &g.flags {
            let hit = |k: &Sk| has_token(&k.text, &g.bin) && has_token(&k.text, f);
            items.push(fill("flag", format!("{} {f}", g.bin), g.name.clone(), &hit));
        }
    }
    for v in &s.veins {
        if v.kind == "shipped-skill" {
            let n = v.title.clone();
            let hit = |k: &Sk| k.name == n || (k.dry && k.wet.contains(&n));
            let mut it = fill("shipped", n.clone(), v.path.clone(), &hit);
            if by_name.get(n.as_str()).is_some_and(|k| !k.dry) && !it.wet.contains(&n) {
                it.wet.push(n.clone());
            }
            items.push(it);
        } else if ["docs", "playbook", "example", "mcp", "guide", "readme"].contains(&v.kind.as_str()) {
            let p = v.path.clone();
            let hit = |k: &Sk| k.vein == p || k.text.contains(&p);
            items.push(fill("file", p.clone(), if v.title.is_empty() { v.kind.clone() } else { v.title.clone() }, &hit));
        }
    }
    // Probe items (only when the surface holds a probe block): strong items
    // join the denominator; one equal to a help-scan item adds evidence only.
    let mut v3: Option<(usize, usize, usize)> = None;
    let mut candidates: Vec<ProbeItem> = vec![];
    let mut stale: Vec<String> = vec![];
    if let Some(pb) = &s.probe {
        for i in items.iter_mut() {
            i.origin = Some("scan".into());
        }
        v3 = Some((items.len(), items.iter().filter(|i| !i.wet.is_empty() && !i.dry.is_empty()).count(), items.iter().filter(|i| i.proven).count()));
        let scripts: Vec<&str> = pb.items.iter().filter(|p| p.kind == "script" && !p.id.starts_with("npm run ") && !p.id.starts_with("make ")).map(|p| p.id.as_str()).collect();
        for p in pb.items.iter().filter(|p| p.strength == probe::STRONG) {
            if p.stale {
                stale.push(p.key());
            }
            let mut keys = vec![p.key()];
            if p.kind == "flag" {
                let (o, f) = probe::flag_owner(&p.id);
                keys.push(format!("flag:{o} --{}", probe::flag_name(f)));
            }
            if let Some(i) = items.iter_mut().find(|i| keys.contains(&format!("{}:{}", i.kind, i.id))) {
                for e in &p.evidence {
                    if !i.evidence.contains(e) {
                        i.evidence.push(e.clone());
                    }
                }
                continue;
            }
            let hit = probe_hit(p, &scripts);
            let mut it = fill(&p.kind, p.id.clone(), p.title.clone(), &|k: &Sk| hit(&k.text));
            it.origin = Some("probe".into());
            it.evidence = p.evidence.clone();
            items.push(it);
        }
        candidates = pb.candidates.clone();
    }
    let mut groups: Vec<Group> = vec![];
    for kind in ["command", "flag", "file", "shipped", "bin", "script", "endpoint", "config", "mcp-tool", "ui"] {
        let g: Vec<&Item> = items.iter().filter(|i| i.kind == kind).collect();
        if g.is_empty() {
            continue;
        }
        groups.push(Group {
            kind: kind.into(),
            total: g.len(),
            wet: g.iter().filter(|i| !i.wet.is_empty()).count(),
            dry: g.iter().filter(|i| !i.dry.is_empty()).count(),
            both: g.iter().filter(|i| !i.wet.is_empty() && !i.dry.is_empty()).count(),
            proven: g.iter().filter(|i| i.proven).count(),
            ..Default::default()
        });
    }
    let total = items.len();
    let pct = |n: usize| if total == 0 { 0.0 } else { (n as f64 * 1000.0 / total as f64).round() / 10.0 };
    let both = items.iter().filter(|i| !i.wet.is_empty() && !i.dry.is_empty()).count();
    let proven = items.iter().filter(|i| i.proven).count();
    let gaps: Vec<Item> = items.iter().filter(|i| i.wet.is_empty() || i.dry.is_empty()).cloned().collect();
    let mut c = Coverage { slug: s.slug.clone(), scanned_ms: s.scanned_ms, scanned: true, total, score: pct(both), proven_score: pct(proven), groups, gaps, items, candidates, stale, ..Default::default() };
    if let Some((t, b, p)) = v3 {
        let pct3 = |n: usize| if t == 0 { 0.0 } else { (n as f64 * 1000.0 / t as f64).round() / 10.0 };
        (c.total_v3, c.score_v3, c.proven_score_v3) = (Some(t), Some(pct3(b)), Some(pct3(p)));
    }
    c
}

/// A command-like token (`npm run build`): not followed by `:` or a word
/// character, so `npm run build` doesn't hit `npm run build:static`.
fn has_cmd(hay: &str, needle: &str) -> bool {
    let mut from = 0;
    while let Some(i) = hay[from..].find(needle) {
        let a = from + i;
        let b = a + needle.len();
        let before = hay[..a].chars().next_back().is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        let after = hay[b..].chars().next().is_none_or(|c| c.is_whitespace() || "\"'`;&|)".contains(c));
        if before && after {
            return true;
        }
        from = a + 1;
        while !hay.is_char_boundary(from) {
            from += 1;
        }
    }
    false
}

/// URL paths a line names: `/api/x`, `http://h:1/api/x`, `$BASE/api/x`.
pub fn line_paths(line: &str) -> Vec<String> {
    let mut v = vec![];
    for tok in line.split(|c: char| c.is_whitespace() || "\"'`(),;<>[]".contains(c)) {
        let path = if let Some(i) = tok.find("://") {
            let rest = &tok[i + 3..];
            rest.find('/').map(|j| &rest[j..]).unwrap_or("/")
        } else if tok.starts_with('/') {
            tok
        } else if let Some(j) = tok.find('/') {
            let head = &tok[..j];
            if head.starts_with('$') || head.ends_with('}') || head.ends_with(')') {
                &tok[j..]
            } else {
                continue;
            }
        } else {
            continue;
        };
        let p = path.split(['?', '#']).next().unwrap_or("");
        let p = if p.len() > 1 { p.trim_end_matches('/') } else { p };
        if !p.is_empty() {
            v.push(p.to_string());
        }
    }
    v
}

/// A concrete path against a template (`{}` is one non-empty segment).
pub fn path_matches(tmpl: &str, path: &str) -> bool {
    let t: Vec<&str> = tmpl.split('/').filter(|s| !s.is_empty()).collect();
    let p: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    t.len() == p.len() && t.iter().zip(p.iter()).all(|(a, b)| *a == "{}" || a == b)
}

/// The line asks for this method: the method token, `-X METHOD`, a client
/// call (`requests.post(`), or a plain `curl`/`wget` for GET.
fn method_on_line(line: &str, m: &str) -> bool {
    if m == "ANY" || has_token(line, m) {
        return true;
    }
    let low = line.to_ascii_lowercase();
    let ml = m.to_ascii_lowercase();
    if low.contains(&format!(".{ml}(")) {
        return true;
    }
    m == "GET" && ((low.contains("curl") && !low.contains("-x") && !low.contains("--request") && !low.contains(" -d") && !low.contains("--data") && !low.contains("-f ")) || low.contains("wget") || (low.contains("fetch(") && !low.contains("method")))
}

/// One line holds the method and a path matching the template.
pub fn endpoint_hit(text: &str, id: &str) -> bool {
    let Some((m, tmpl)) = id.split_once(' ') else { return false };
    text.lines().any(|l| line_paths(l).iter().any(|p| path_matches(tmpl, p)) && method_on_line(l, m))
}

/// The hit rule of a probe item (spec v4 §3).
fn probe_hit<'a>(p: &'a ProbeItem, scripts: &'a [&'a str]) -> Box<dyn Fn(&str) -> bool + 'a> {
    let owner_hit = move |t: &str, owner: &str| -> bool {
        if owner.contains('/') || owner.ends_with(".sh") || owner.ends_with(".py") {
            let bn = owner.rsplit('/').next().unwrap_or(owner);
            t.contains(owner) || (scripts.iter().filter(|s| s.rsplit('/').next() == Some(bn)).count() == 1 && has_token(t, bn))
        } else {
            has_token(t, owner)
        }
    };
    let id = p.id.as_str();
    match p.kind.as_str() {
        "bin" => Box::new(move |t: &str| has_token(t, id)),
        "command" => Box::new(move |t: &str| has_token(t, id)),
        "flag" => Box::new(move |t: &str| {
            let (o, f) = probe::flag_owner(id);
            let n = probe::flag_name(f);
            owner_hit(t, o) && (has_token(t, &format!("-{n}")) || has_token(t, &format!("--{n}")))
        }),
        "script" => Box::new(move |t: &str| {
            if let Some(r) = id.strip_prefix("npm run ") {
                let (k, dir) = r.rsplit_once('@').unwrap_or((r, "."));
                has_cmd(t, &format!("npm run {k}")) || (dir != "." && has_cmd(t, &format!("npm --prefix {dir} run {k}")))
            } else if let Some(r) = id.strip_prefix("make ") {
                let (k, dir) = r.rsplit_once('@').unwrap_or((r, "."));
                has_cmd(t, &format!("make {k}")) || has_cmd(t, &format!("make -C {dir} {k}"))
            } else {
                owner_hit(t, id)
            }
        }),
        "endpoint" => Box::new(move |t: &str| endpoint_hit(t, id)),
        "config" => Box::new(move |t: &str| {
            if let Some(n) = id.strip_prefix("env:") {
                has_token(t, n)
            } else {
                let k = id.strip_prefix("config:").unwrap_or(id);
                let last = k.rsplit('.').next().unwrap_or(k);
                has_token(t, k) || t.lines().any(|l| l.to_ascii_lowercase().contains("config") && l.contains(&format!("\"{last}\"")))
            }
        }),
        "mcp-tool" => Box::new(move |t: &str| has_token(t, id.rsplit(' ').next().unwrap_or(id))),
        "ui" => Box::new(move |t: &str| {
            let r = id.strip_prefix("ui:").unwrap_or(id);
            if let Some(dir) = r.strip_prefix("extension:") {
                return t.contains(&format!("{dir}/manifest.json")) || (has_token(t, dir) && t.contains("extension"));
            }
            (r != "/" && has_token(t, r)) || t.lines().any(|l| line_paths(l).iter().any(|p| path_matches(r, p)) && (l.contains("http://") || l.contains("https://")))
        }),
        _ => Box::new(|_: &str| false),
    }
}

/// One `@@BIN <bin>` section of the scan.
fn section(help: &str, bin: &str) -> String {
    let mut on = false;
    let mut t = String::new();
    for l in help.lines() {
        if let Some(b) = l.strip_prefix("@@BIN ") {
            on = b.trim() == bin;
            continue;
        }
        if l.starts_with("@@GEAR ") {
            on = false;
            continue;
        }
        if on {
            t.push_str(l);
            t.push('\n');
        }
    }
    t
}

/// Gap loop only: mark retired items ("<kind>:<id>" -> (state, reason)) and
/// fill the open / unreachable / not-cartridge counts. Retired items leave
/// `gaps` (they are not open gaps) but stay in `total` and the scores.
pub fn apply_retired(c: &mut Coverage, retired: &std::collections::BTreeMap<String, (String, String)>) {
    for i in c.items.iter_mut().chain(c.gaps.iter_mut()) {
        if i.proven {
            continue;
        }
        if let Some((st, why)) = retired.get(&format!("{}:{}", i.kind, i.id)) {
            i.retired = Some(st.clone());
            i.retire_reason = Some(why.clone());
        }
    }
    c.gaps.retain(|i| i.retired.is_none());
    let count = |it: &[&Item]| -> (usize, usize, usize) {
        let u = it.iter().filter(|i| i.retired.as_deref() == Some("unreachable")).count();
        let n = it.iter().filter(|i| i.retired.as_deref() == Some("not-cartridge")).count();
        let o = it.iter().filter(|i| !i.proven && i.retired.is_none()).count();
        (o, u, n)
    };
    for g in c.groups.iter_mut() {
        let it: Vec<&Item> = c.items.iter().filter(|i| i.kind == g.kind).collect();
        let (o, u, n) = count(&it);
        (g.open, g.unreachable, g.not_cartridge) = (Some(o), Some(u), Some(n));
    }
    let it: Vec<&Item> = c.items.iter().collect();
    let (o, u, n) = count(&it);
    (c.open, c.unreachable, c.not_cartridge) = (Some(o), Some(u), Some(n));
}

/// A readable report next to the JSON.
pub fn markdown(c: &Coverage) -> String {
    let m = markdown_base(c);
    if c.score_v3.is_none() {
        return m;
    }
    m + &markdown_probe(c)
}

/// Probe stage only: the v3 line (help-scan items alone), the stale probe
/// items and the weak candidates (never scored).
fn markdown_probe(c: &Coverage) -> String {
    let probe_n = c.items.iter().filter(|i| i.origin.as_deref() == Some("probe")).count();
    let mut m = format!(
        "\n## Probe stage\n\nHeadline score above: all {} items ({} from probes). **v3 score** (help-scan items only, comparable to before probes): **{}%** covered, **{}%** proven, across {} items.\n",
        c.total,
        probe_n,
        c.score_v3.unwrap_or(0.0),
        c.proven_score_v3.unwrap_or(0.0),
        c.total_v3.unwrap_or(0)
    );
    if !c.stale.is_empty() {
        m.push_str(&format!("\n### Stale probe items ({}): a later probe no longer saw them; kept in the denominator\n\n", c.stale.len()));
        for k in &c.stale {
            m.push_str(&format!("- `{}`\n", k.replace('|', "/")));
        }
    }
    m.push_str(&format!("\n### Candidates ({}): weak evidence only, not scored\n\n| kind | id | evidence |\n|---|---|---|\n", c.candidates.len()));
    for i in c.candidates.iter().take(500) {
        let ev: Vec<String> = i.evidence.iter().take(2).map(|e| format!("{} {}", e.probe, e.src)).collect();
        m.push_str(&format!("| {} | `{}` | {} |\n", i.kind, i.id.replace('|', "/"), ev.join("; ").replace('|', "/")));
    }
    m
}

fn markdown_base(c: &Coverage) -> String {
    if c.open.is_some() {
        return markdown_gap(c);
    }
    let mut m = format!("# Coverage: {}\n\nScore: **{}%** covered by both a wet and a dry skill, **{}%** proven both ways, across {} surface items.\n\n| surface | items | wet | dry | both | proven |\n|---|---|---|---|---|---|\n", c.slug, c.score, c.proven_score, c.total);
    for g in &c.groups {
        m.push_str(&format!("| {} | {} | {} | {} | {} | {} |\n", g.kind, g.total, g.wet, g.dry, g.both, g.proven));
    }
    m.push_str("\n## Gaps\n\n| kind | item | missing |\n|---|---|---|\n");
    for i in &c.gaps {
        let miss = match (i.wet.is_empty(), i.dry.is_empty()) {
            (true, true) => "wet + dry",
            (true, false) => "wet",
            _ => "dry",
        };
        m.push_str(&format!("| {} | `{}` | {} |\n", i.kind, i.id.replace('|', "/"), miss));
    }
    m
}

/// The report with the gap loop's states: proven / unreachable / not-cartridge / open per kind.
fn markdown_gap(c: &Coverage) -> String {
    let mut m = format!(
        "# Coverage: {}\n\nScore: **{}%** covered by both a wet and a dry skill, **{}%** proven both ways, across {} surface items. Open gaps: **{}** (unreachable {}, not-cartridge {}; retired items stay in the denominator).\n\n| surface | items | wet | dry | both | proven | unreachable | not-cartridge | open |\n|---|---|---|---|---|---|---|---|---|\n",
        c.slug,
        c.score,
        c.proven_score,
        c.total,
        c.open.unwrap_or(0),
        c.unreachable.unwrap_or(0),
        c.not_cartridge.unwrap_or(0)
    );
    for g in &c.groups {
        m.push_str(&format!("| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n", g.kind, g.total, g.wet, g.dry, g.both, g.proven, g.unreachable.unwrap_or(0), g.not_cartridge.unwrap_or(0), g.open.unwrap_or(0)));
    }
    m.push_str("\n## Gaps (open)\n\n| kind | item | missing |\n|---|---|---|\n");
    for i in &c.gaps {
        let miss = match (i.wet.is_empty(), i.dry.is_empty()) {
            (true, true) => "wet + dry",
            (true, false) => "wet",
            _ => "dry",
        };
        m.push_str(&format!("| {} | `{}` | {} |\n", i.kind, i.id.replace('|', "/"), miss));
    }
    for (st, head) in [("unreachable", "Unreachable"), ("not-cartridge", "Not cartridge")] {
        let rows: Vec<&Item> = c.items.iter().filter(|i| i.retired.as_deref() == Some(st)).collect();
        m.push_str(&format!("\n## {head} ({})\n\n| kind | item | reason |\n|---|---|---|\n", rows.len()));
        for i in rows {
            m.push_str(&format!("| {} | `{}` | {} |\n", i.kind, i.id.replace('|', "/"), i.retire_reason.as_deref().unwrap_or("").replace('|', "/")));
        }
    }
    m
}

/// Write `body` to `p` only when the file doesn't already hold exactly it
/// (an unchanged report keeps its bytes and its mtime). True when written.
fn write_if_changed(p: &Path, body: &[u8]) -> bool {
    if std::fs::read(p).is_ok_and(|have| have == body) {
        return false;
    }
    std::fs::write(p, body).is_ok()
}

/// The coverage report (`reports/<slug>.coverage.{json,md}`) of the library
/// this task works on (`miner::lib_dir()`: the shadow inside a REPLAY job).
/// A report whose content is unchanged is not rewritten.
pub fn write_report(root: &Path, c: &Coverage) {
    let r = reports(root);
    let json = serde_json::to_string_pretty(c).unwrap_or_default();
    let md = markdown(c);
    let jp = r.join(format!("{}.coverage.json", c.slug));
    let mp = r.join(format!("{}.coverage.md", c.slug));
    if std::fs::read(&jp).is_ok_and(|b| b == json.as_bytes()) && std::fs::read(&mp).is_ok_and(|b| b == md.as_bytes()) {
        return;
    }
    let _ = std::fs::create_dir_all(&r);
    write_if_changed(&jp, json.as_bytes());
    write_if_changed(&mp, md.as_bytes());
}

/// The Workbench's coverage VIEW (`sandbox_coverage`): it saves the report
/// it computed, except while a REPLAY job runs into a shadow library
/// (`shadow_job_live`). The view is computed outside the job's shadow scope,
/// so it would land in the real library mid-run; the run never writes there.
/// Returns true when the report was (or would have been) saved.
pub fn save_view_report(root: &Path, c: &Coverage, shadow_job_live: bool) -> bool {
    if !c.scanned || shadow_job_live {
        return false;
    }
    write_report(root, c);
    true
}

/// Every cartridge with a saved surface, scored (Workbench).
pub fn all(root: &Path) -> Vec<Coverage> {
    let mut v = vec![];
    if let Ok(rd) = std::fs::read_dir(reports(root)) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if let Some(slug) = n.strip_suffix(".surface.json") {
                let mut c = compute(root, slug);
                c.items.clear();
                v.push(c);
            }
        }
    }
    v.sort_by(|a, b| a.slug.cmp(&b.slug));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_report_skips_unchanged_content() {
        let root = std::env::temp_dir().join(format!("dos-cov-same-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let c = Coverage { slug: "x".into(), scanned: true, total: 3, ..Default::default() };
        write_report(&root, &c);
        let r = root.join(miner::LIBRARY_DIR).join(REPORTS);
        let (jp, mp) = (r.join("x.coverage.json"), r.join("x.coverage.md"));
        assert!(jp.is_file() && mp.is_file());
        // Age both files, then write the same coverage again: nothing is rewritten.
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        for p in [&jp, &mp] {
            std::fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(old).unwrap();
        }
        write_report(&root, &c);
        assert_eq!(std::fs::metadata(&jp).unwrap().modified().unwrap(), old);
        assert_eq!(std::fs::metadata(&mp).unwrap().modified().unwrap(), old);
        // Changed content is written.
        let c2 = Coverage { total: 4, ..c.clone() };
        write_report(&root, &c2);
        assert_ne!(std::fs::metadata(&jp).unwrap().modified().unwrap(), old);
        assert_eq!(std::fs::read_to_string(&jp).unwrap(), serde_json::to_string_pretty(&c2).unwrap());
        // The Workbench view saves it, except while a shadow (REPLAY) job runs.
        let c3 = Coverage { total: 5, ..c.clone() };
        assert!(!save_view_report(&root, &c3, true));
        assert_eq!(std::fs::read_to_string(&jp).unwrap(), serde_json::to_string_pretty(&c2).unwrap());
        assert!(save_view_report(&root, &c3, false));
        assert_eq!(std::fs::read_to_string(&jp).unwrap(), serde_json::to_string_pretty(&c3).unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn sk(name: &str, dry: bool, proven: bool, wet: &[&str], text: &str) -> Sk {
        Sk { name: name.into(), dry, proven, vein: String::new(), wet: wet.iter().map(|s| s.to_string()).collect(), text: text.into() }
    }

    /// A flag-only CLI (argparse style): one `options:` heading (argparse), no
    /// subcommands, 10 flags plus --help.
    const FLAT_HELP: &str = "@@BIN tune\nusage: tune [-h] [--model str] ...\n\noptions:\n  -h, --help            show this help message and exit\n  --model str           Model id.\n  --dtypes list[str]    Dtypes to try.\n  --quantization {NONE,BNB_4BIT}\n                        Quantization.\n  --batch-size int      Batch size.\n  --n-trials int        Trials.\n  --seed {int,null}     Seed.\n  --save-directory {str,null}\n                        Where to save.\n  --upload-repo-id {str,null}\n                        Repo.\n  --offload-outputs-to-cpu, --no-offload-outputs-to-cpu\n                        Offload.\n";

    fn grouped_help() -> String {
        "@@BIN conv\nUsage: conv [OPTIONS] FILE\n\nInput options:\n  -i, --input <f>     input\n  --format <x>        format\n  --encoding <e>      encoding\n\nOutput options:\n  -o, --output <f>    output\n  --overwrite         overwrite\n  --compress          compress\n\nGeneral:\n  -v, --verbose       verbose\n  --quiet             quiet\n  -h, --help          help\n@@GEAR x\n".to_string()
    }

    #[test]
    fn flag_veins_headings_path() {
        let help = grouped_help();
        let cmds = flag_cmds(&help);
        assert_eq!(cmds.len(), 1, "no subcommands and 8 flags: detected");
        assert_eq!(cmds[0].2.len(), 8);
        let g = heading_flag_groups("conv", &cmds[0].1).expect("three headings hold flags");
        let names: Vec<(&str, &str, usize, &str)> = g.iter().map(|x| (x.name.as_str(), x.slug.as_str(), x.flags.len(), x.source.as_str())).collect();
        assert_eq!(names, vec![("Input options", "input-options", 3, "headings"), ("Output options", "output-options", 3, "headings"), ("General", "general", 2, "headings")]);
        assert_eq!(g[0].vein().path, "flags:conv/input-options");
        assert_eq!(g[0].vein().kind, FLAG_VEIN_KIND);
        assert!(g[0].vein().title.contains("--input, --format, --encoding"));
        // A single `options:` heading is not a grouping: the model path takes it.
        let flat = flag_cmds(FLAT_HELP);
        assert_eq!(flat[0].2.len(), 10);
        assert!(heading_flag_groups("tune", &flat[0].1).is_none());
        // Below the threshold, or with subcommands: no flag veins.
        assert!(flag_cmds("@@BIN few\nOptions:\n  --a  a\n  --b  b\n").is_empty());
        let with_cmds = format!("{}Commands:\n  run    Run it\n", FLAT_HELP);
        assert!(flag_cmds(&with_cmds).is_empty(), "a command with subcommands keeps its command veins");
    }

    #[test]
    fn flag_groups_every_flag_exactly_once() {
        let all: Vec<String> = ["--a", "--b", "--c", "--d"].iter().map(|x| x.to_string()).collect();
        let g = |v: &[(&str, &[&str])]| -> Vec<(String, Vec<String>)> { v.iter().map(|(n, f)| (n.to_string(), f.iter().map(|x| x.to_string()).collect())).collect() };
        assert!(validate_flag_groups(&all, &g(&[("x", &["--a", "--b"]), ("y", &["--c", "--d"])]), 16).is_ok());
        let e = validate_flag_groups(&all, &g(&[("x", &["--a", "--b"]), ("y", &["--c"])]), 16).unwrap_err();
        assert!(e.contains("in no group") && e.contains("--d"), "{e}");
        let e = validate_flag_groups(&all, &g(&[("x", &["--a", "--b", "--c"]), ("y", &["--c", "--d"])]), 16).unwrap_err();
        assert!(e.contains("--c is in more than one group"), "{e}");
        let e = validate_flag_groups(&all, &g(&[("x", &["--a", "--b"]), ("y", &["--c", "--d", "--zzz"])]), 16).unwrap_err();
        assert!(e.contains("unknown flag --zzz"), "{e}");
        assert!(validate_flag_groups(&all, &g(&[("x", &["--a", "--b", "--c", "--d"])]), 16).is_err(), "one group is no grouping");
        assert!(validate_flag_groups(&all, &g(&[("", &["--a", "--b"]), ("y", &["--c", "--d"])]), 16).is_err());
        assert!(validate_flag_groups(&all, &g(&[("x", &["--a", "--b"]), ("y", &[]), ("z", &["--c", "--d"])]), 16).is_err());
        assert!(validate_flag_groups(&all, &g(&[("w", &["--a"]), ("x", &["--b"]), ("y", &["--c"]), ("z", &["--d"])]), 3).is_err(), "too many groups");
        // The model's reply is validated, never repaired.
        let ok = parse_flag_groups("Sure:\n```json\n{\"groups\":[{\"name\":\"Load\",\"flags\":[\"--b\",\"--a\"]},{\"name\":\"Load\",\"flags\":[\"--c\",\"--d\"]}]}\n```", "t", &all).unwrap();
        assert_eq!((ok[0].flags.clone(), ok[0].slug.as_str(), ok[1].slug.as_str(), ok[0].source.as_str()), (vec!["--a".to_string(), "--b".to_string()], "load", "load-2", "model"), "help order; unique slugs");
        assert!(parse_flag_groups("{\"groups\":[{\"name\":\"A\",\"flags\":[\"--a\",\"--b\"]},{\"name\":\"B\",\"flags\":[\"--c\"]}]}", "t", &all).unwrap_err().contains("in no group"));
        assert!(parse_flag_groups("no json here", "t", &all).is_err());
        // The fallback puts every flag in exactly one group too.
        let many: Vec<String> = (0..19).map(|i| format!("--f{i}")).collect();
        let fb = in_order_flag_groups("t", &many);
        assert_eq!(fb.iter().map(|g| g.flags.len()).collect::<Vec<_>>(), vec![8, 8, 3]);
        assert_eq!(fb[2].name, "flags 17-19");
        assert!(validate_flag_groups(&many, &fb.iter().map(|g| (g.name.clone(), g.flags.clone())).collect::<Vec<_>>(), 16).is_ok());
    }

    #[test]
    fn flag_groups_are_counted() {
        let all = flag_cmds(FLAT_HELP)[0].2.clone();
        let groups = make_flag_groups("tune", &all, vec![("Model".into(), all[..4].to_vec()), ("Run".into(), all[4..].to_vec())], "model");
        let mut s = Surface { slug: "tune".into(), scanned_ms: 1, help: FLAT_HELP.into(), ..Default::default() };
        let before = score(&s, &[]);
        s.flag_groups = groups.clone();
        let sks = vec![sk("tune-load", false, true, &[], "tune --model x --dtypes auto"), sk("tune-load-use", true, true, &["tune-load"], "run `tune --model m --dtypes auto`")];
        let c = score(&s, &sks);
        assert_eq!(c.total, before.total + 10, "every grouped flag is a coverage item");
        let fl: Vec<&Item> = c.items.iter().filter(|i| i.kind == "flag").collect();
        assert_eq!(fl.len(), 10);
        assert_eq!(fl[0].id, "tune --model");
        assert!(fl[0].proven && fl[1].proven && !fl[2].proven, "covered when a skill names the command and the flag");
        assert!(flag_group_covered(&groups[0], "tune --model --dtypes --quantization --batch-size") && !flag_group_covered(&groups[0], "tune --model"));
    }

    /// REA (and every CLI with subcommands) is untouched: nothing detected,
    /// and a surface saved before flag veins reads and writes back unchanged.
    #[test]
    fn rea_surfaces_get_no_flag_veins() {
        let (s, sks) = rea_like();
        assert!(flag_cmds(&s.help).is_empty());
        let j = serde_json::to_string(&s).unwrap();
        assert!(!j.contains("flag_groups"), "no new key in a surface without flag groups");
        let back: Surface = serde_json::from_str(&j).unwrap();
        assert_eq!(back, s);
        assert_eq!(score(&back, &sks), score(&s, &sks));
        let m = surface_with_mcp(true);
        assert!(flag_cmds(&m.help).is_empty());
    }

    /// Golden gate (with SB_GOLDEN_ROOT): no surface in the real library
    /// (REA, cli-anything) has a command the flag-vein detector would fire on.
    #[test]
    #[ignore]
    fn golden_no_flag_veins_in_real_library() {
        let Ok(root) = std::env::var("SB_GOLDEN_ROOT") else { return };
        let rep = std::path::PathBuf::from(root).join(miner::lib_dir()).join(REPORTS);
        let mut n = 0;
        for e in std::fs::read_dir(&rep).unwrap().flatten() {
            let f = e.file_name().to_string_lossy().to_string();
            if let Some(slug) = f.strip_suffix(".surface.json") {
                let s: Surface = serde_json::from_str(&std::fs::read_to_string(e.path()).unwrap()).unwrap();
                assert!(s.flag_groups.is_empty(), "{slug}");
                assert!(flag_cmds(&s.help).is_empty(), "{slug}: {:?}", flag_cmds(&s.help).iter().map(|x| &x.0).collect::<Vec<_>>());
                println!("NO_FLAG_VEINS {slug}");
                n += 1;
            }
        }
        assert!(n > 0);
    }

    #[test]
    fn tokens_are_whole_words() {
        assert!(has_token("run `rea scan --out x`", "rea scan"));
        assert!(!has_token("rea scanner", "rea scan"));
        assert!(!has_token("rea scan-all", "rea scan"));
        assert!(has_token("a --output-root b", "--output-root"));
        assert!(!has_token("a --output-root b", "--output"));
    }

    #[test]
    fn flags_come_from_option_rows_only() {
        let h = "Usage: rea scan [options] <file>\n\nOptions:\n  -o, --output-root <dir>  where\n  --json                   json\n  -h, --help               help\nSee --not-a-flag in text\n";
        assert_eq!(flags(h), vec!["--output-root".to_string(), "--json".to_string()]);
    }

    #[test]
    fn command_help_round_trips() {
        let out = "@@CMD rea scan\nUsage: rea scan\n  --json  x\n@@CMD rea doctor\nUsage: rea doctor\n";
        let v = parse_command_help(out);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].0, "rea scan");
        assert!(v[0].1.contains("--json"));
        assert!(command_help_script(&[("rea".into(), "scan".into()), ("bad bin".into(), "x".into())]).contains("timeout 8 rea scan --help"));
        assert!(!command_help_script(&[("bad bin".into(), "x".into())]).contains("bad"));
    }

    #[test]
    fn scores_commands_flags_files_and_shipped() {
        let s = Surface {
            slug: "rea".into(),
            scanned_ms: 1,
            help: "@@BIN rea\nUsage: rea\nCommands:\n  scan    Scan a file\n  doctor  Check gear\n".into(),
            command_help: vec![("rea scan".into(), "Options:\n  --json  j\n  --deep  d\n".into())],
            veins: vec![
                Vein { kind: "docs".into(), path: "docs/guide.md".into(), title: "Guide".into() },
                Vein { kind: "shipped-skill".into(), path: ".agents/skills/bug-fix/SKILL.md".into(), title: "bug-fix".into() },
            ],
            probe: None,
            flag_groups: vec![],
        };
        let sks = vec![
            sk("scan-files", false, true, &[], "Run `rea scan --json`. See docs/guide.md"),
            sk("scan-use", true, true, &["scan-files"], "Prompts: scan my file\n`rea scan --json x`"),
            sk("bug-fix", false, true, &[], "shipped"),
            sk("doctor-src", false, false, &[], "how rea doctor works"),
        ];
        let c = score(&s, &sks);
        let get = |id: &str| c.items.iter().find(|i| i.id == id).unwrap().clone();
        assert_eq!(get("rea scan").wet, vec!["scan-files"]);
        assert_eq!(get("rea scan").dry, vec!["scan-use"]);
        assert!(get("rea scan").proven);
        assert!(get("rea scan --json").proven);
        assert!(get("rea scan --deep").wet.is_empty());
        assert!(get("rea doctor").dry.is_empty() && !get("rea doctor").wet.is_empty());
        assert_eq!(get("docs/guide.md").dry, vec!["scan-use"]);
        assert_eq!(get("bug-fix").wet, vec!["bug-fix"]);
        assert!(get("bug-fix").dry.is_empty());
        // 6 items: 2 commands, 2 flags, 1 file, 1 shipped. Both: scan, --json, guide.
        assert_eq!(c.total, 6);
        assert_eq!(c.score, 50.0);
        assert_eq!(c.proven_score, 50.0);
        assert_eq!(c.gaps.len(), 3);
        assert!(markdown(&c).contains("| flag | 2 | 1 | 1 | 1 | 1 |"));
    }

    fn surface_with_mcp(nested: bool) -> Surface {
        let mut command_help = vec![("rea scan".to_string(), "Options:\n  --json  j\n".to_string()), ("rea mcp".to_string(), "Usage: rea mcp <command>\n\nCommands:\n  add     Add a server\n  doctor  Check servers\n\nOptions:\n  --quiet  q\n".to_string())];
        if nested {
            command_help.push(("rea mcp add".into(), "Usage: rea mcp add\nOptions:\n  --name <n>  n\n".into()));
            command_help.push(("rea mcp doctor".into(), "Usage: rea mcp doctor\n".into()));
        }
        Surface { slug: "rea".into(), scanned_ms: 1, help: "@@BIN rea\nUsage: rea\nCommands:\n  scan    Scan a file\n  mcp     MCP servers\n".into(), command_help, veins: vec![], probe: None, flag_groups: vec![] }
    }

    #[test]
    fn nested_scan_is_gated_and_additive() {
        let sks = vec![sk("mcp-add", false, true, &[], "rea mcp add --name x")];
        // No nested keys in the surface (every surface saved so far): nothing changes.
        let flat = score(&surface_with_mcp(false), &sks);
        assert_eq!(flat.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), vec!["rea scan", "rea scan --json", "rea mcp", "rea mcp --quiet"]);
        // With the nested level scanned: the subcommands and their flags join the surface.
        let deep = score(&surface_with_mcp(true), &sks);
        let ids: Vec<&str> = deep.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["rea scan", "rea scan --json", "rea mcp", "rea mcp --quiet", "rea mcp add", "rea mcp add --name", "rea mcp doctor"]);
        assert_eq!(deep.items[4].title, "Add a server");
        assert_eq!(deep.items[4].wet, vec!["mcp-add"]);
        // What the scan reads one level down, within the cap.
        let first = surface_with_mcp(false).command_help;
        assert_eq!(nested_commands(&first, 400), vec![("rea".to_string(), "mcp add".to_string()), ("rea".to_string(), "mcp doctor".to_string())]);
        assert_eq!(nested_commands(&first, 3).len(), 1);
        assert!(nested_commands(&first, 2).is_empty());
        let script = command_help_script(&[("rea".into(), "mcp add".into()), ("rea".into(), "mcp; rm".into()), ("rea".into(), "mcp  add".into())]);
        assert!(script.contains("timeout 8 rea mcp add --help"));
        assert!(!script.contains("rm") && !script.contains("mcp  add"));
        // A program that ignores the subcommand prints the parent's help: dropped.
        let kept = keep_nested(&first, vec![("rea mcp add".into(), "Usage: rea mcp add\n".into()), ("rea mcp doctor".into(), first[1].1.clone()), ("rea mcp x".into(), "\n".into())]);
        assert_eq!(kept.len(), 1);
        // Single-word commands: the scan script is what it always was.
        assert_eq!(command_help_script(&[("rea".into(), "scan".into())]), "echo '@@CMD rea scan'; timeout 8 rea scan --help 2>&1 | head -160; true");
    }

    #[test]
    fn retired_items_are_reported_and_not_open_gaps() {
        let s = surface_with_mcp(false);
        let mut c = score(&s, &[sk("scan-w", false, true, &[], "rea scan --json")]);
        // Off (no gap loop): the JSON and the report carry none of the new keys.
        let j = serde_json::to_string(&c).unwrap();
        assert!(!j.contains("\"open\"") && !j.contains("unreachable") && !j.contains("retired") && !j.contains("not_cartridge"));
        assert!(markdown(&c).starts_with("# Coverage: rea\n\nScore:") && !markdown(&c).contains("unreachable"));
        let total = c.total;
        let gaps = c.gaps.len();
        let mut r = std::collections::BTreeMap::new();
        r.insert("command:rea mcp".to_string(), ("unreachable".to_string(), "needs: network".to_string()));
        r.insert("flag:rea mcp --quiet".to_string(), ("not-cartridge".to_string(), "x".to_string()));
        apply_retired(&mut c, &r);
        assert_eq!(c.total, total, "the denominator is unchanged");
        assert_eq!(c.gaps.len(), gaps - 2);
        assert_eq!((c.open, c.unreachable, c.not_cartridge), (Some(2), Some(1), Some(1)));
        let g = c.groups.iter().find(|g| g.kind == "command").unwrap();
        assert_eq!((g.open, g.unreachable, g.not_cartridge), (Some(1), Some(1), Some(0)));
        let md = markdown(&c);
        assert!(md.contains("| command | 2 | 1 | 0 | 0 | 0 | 1 | 0 | 1 |"), "{md}");
        assert!(md.contains("| command | `rea mcp` | needs: network |"));
        assert!(md.contains("## Not cartridge (1)"));
    }

    fn probe_item(kind: &str, id: &str, strength: &str) -> ProbeItem {
        ProbeItem { kind: kind.into(), id: id.into(), strength: strength.into(), group: probe::group_of(kind, id), evidence: vec![Evidence { probe: "P1".into(), src: "src/x.go:1".into(), excerpt: "x".into() }], ..Default::default() }
    }

    fn rea_like() -> (Surface, Vec<Sk>) {
        let s = Surface {
            slug: "rea".into(),
            scanned_ms: 1,
            help: "@@BIN rea\nUsage: rea\nCommands:\n  scan    Scan a file\n  doctor  Check gear\n".into(),
            command_help: vec![("rea scan".into(), "Options:\n  --json  j\n  --deep  d\n".into())],
            veins: vec![Vein { kind: "docs".into(), path: "docs/guide.md".into(), title: "Guide".into() }],
            probe: None,
            flag_groups: vec![],
        };
        let sks = vec![
            sk("scan-files", false, true, &[], "Run `rea scan --json`. See docs/guide.md\ncurl -s http://127.0.0.1:8787/api/tasks/42\nsrv -addr 127.0.0.1:1 -data /tmp/d\nAPP_PG_DSN=x npm run build"),
            sk("scan-use", true, true, &["scan-files"], "Prompts: scan my file\n`rea scan --json x`\ncurl -X POST $BASE/api/tasks -d '{}'\nsrv -addr x"),
        ];
        (s, sks)
    }

    #[test]
    fn probe_off_is_byte_identical() {
        let (s, sks) = rea_like();
        // The surface JSON has no probe key, and loads back the same.
        let sj = serde_json::to_string(&s).unwrap();
        assert!(!sj.contains("probe"));
        let back: Surface = serde_json::from_str(&sj).unwrap();
        assert_eq!(back, s);
        // An old surface file (no probe key at all) loads as probe: None.
        let old: Surface = serde_json::from_str(r#"{"slug":"rea","scanned_ms":1,"help":"","command_help":[],"veins":[]}"#).unwrap();
        assert!(old.probe.is_none());
        let c = score(&s, &sks);
        let j = serde_json::to_string_pretty(&c).unwrap();
        for k in ["origin", "evidence", "score_v3", "proven_score_v3", "total_v3", "candidates", "stale"] {
            assert!(!j.contains(&format!("\"{k}\"")), "probe-off JSON gained {k}");
        }
        // Exactly the fields and order the gap build wrote (items of a scan surface).
        assert!(j.starts_with("{\n  \"slug\": \"rea\",\n  \"scanned_ms\": 1,\n  \"scanned\": true,\n  \"total\": 5,"), "{j}");
        let it = serde_json::to_string(&c.items[0]).unwrap();
        assert_eq!(it, r#"{"kind":"command","id":"rea scan","title":"Scan a file","wet":["scan-files"],"dry":["scan-use"],"proven":true}"#);
        // The markdown is the base report with nothing appended.
        assert_eq!(markdown(&c), markdown_base(&c));
        assert!(!markdown(&c).contains("Probe stage"));
        // No probe kinds in the groups; the old four only.
        assert!(c.groups.iter().all(|g| ["command", "flag", "file", "shipped"].contains(&g.kind.as_str())));
    }

    #[test]
    fn probe_items_score_by_kind_and_v3_stays_the_old_score() {
        let (mut s, sks) = rea_like();
        let before = score(&s, &sks);
        s.probe = Some(ProbeBlock {
            items: vec![
                probe_item("endpoint", "GET /api/tasks/{}", probe::STRONG),
                probe_item("endpoint", "POST /api/tasks", probe::STRONG),
                probe_item("endpoint", "DELETE /api/tasks/{}", probe::STRONG),
                probe_item("bin", "srv", probe::STRONG),
                probe_item("flag", "srv -addr", probe::STRONG),
                probe_item("flag", "srv -proxy", probe::STRONG),
                probe_item("config", "env:APP_PG_DSN", probe::STRONG),
                probe_item("script", "npm run build@web", probe::STRONG),
                probe_item("script", "npm run build:static@web", probe::STRONG),
                // equal to a help-scan item: adds evidence, no second item
                probe_item("flag", "rea scan -json", probe::STRONG),
            ],
            candidates: vec![probe_item("endpoint", "ANY /api/debug", probe::WEAK)],
            ..Default::default()
        });
        let c = score(&s, &sks);
        // v3 = exactly the score without probes
        assert_eq!((c.total_v3, c.score_v3, c.proven_score_v3), (Some(before.total), Some(before.score), Some(before.proven_score)));
        let get = |id: &str| c.items.iter().find(|i| i.id == id).unwrap().clone();
        assert_eq!(c.items.iter().filter(|i| i.id == "rea scan --json").count(), 1);
        assert_eq!(get("rea scan --json").origin.as_deref(), Some("scan"));
        assert!(get("rea scan --json").evidence.iter().any(|e| e.probe == "P1"));
        assert!(c.items.iter().all(|i| i.id != "rea scan -json"));
        assert_eq!(c.total, before.total + 9, "candidates and the duplicate are not scored");
        // hit rules
        assert_eq!(get("GET /api/tasks/{}").wet, vec!["scan-files"]);
        assert!(get("GET /api/tasks/{}").dry.is_empty(), "the dry skill has no GET of that path");
        assert_eq!(get("POST /api/tasks").dry, vec!["scan-use"]);
        assert!(get("POST /api/tasks").wet.is_empty());
        assert!(get("DELETE /api/tasks/{}").wet.is_empty());
        assert!(get("srv").proven && get("srv -addr").proven);
        assert!(get("srv -proxy").wet.is_empty());
        assert_eq!(get("env:APP_PG_DSN").wet, vec!["scan-files"]);
        assert_eq!(get("npm run build@web").wet, vec!["scan-files"]);
        assert!(get("npm run build:static@web").wet.is_empty(), "npm run build doesn't hit build:static");
        assert_eq!(get("srv").origin.as_deref(), Some("probe"));
        assert_eq!(c.candidates.len(), 1);
        assert!(c.groups.iter().any(|g| g.kind == "endpoint" && g.total == 3));
        let md = markdown(&c);
        assert!(md.contains("**v3 score**") && md.contains("### Candidates (1)") && md.contains("ANY /api/debug"));
        // stale probe items stay scored and are listed
        let mut s2 = s.clone();
        s2.probe.as_mut().unwrap().items[2].stale = true;
        let c2 = score(&s2, &sks);
        assert_eq!(c2.total, c.total);
        assert_eq!(c2.stale, vec!["endpoint:DELETE /api/tasks/{}".to_string()]);
    }

    #[test]
    fn endpoint_template_matching() {
        assert!(endpoint_hit("curl -s http://127.0.0.1:8787/api/tasks/7?x=1", "GET /api/tasks/{}"));
        assert!(!endpoint_hit("curl -s http://127.0.0.1:8787/api/tasks/7/run", "GET /api/tasks/{}"));
        assert!(!endpoint_hit("curl -X POST http://h/api/tasks/7", "GET /api/tasks/{}"));
        assert!(endpoint_hit("curl -X POST \"$BASE/api/tasks\" -d @x.json", "POST /api/tasks"));
        assert!(endpoint_hit("r = requests.post(f\"{base}/api/tasks\", json=x)", "POST /api/tasks") || endpoint_hit("requests.post('/api/tasks')", "POST /api/tasks"));
        assert!(endpoint_hit("GET /api/health returns 200", "GET /api/health"));
        assert!(!endpoint_hit("see /api/health", "POST /api/health"));
        assert!(endpoint_hit("wget -qO- ${URL}/metrics", "ANY /metrics"));
        assert!(path_matches("/a/{}/b", "/a/${ID}/b") && !path_matches("/a/{}", "/a"));
        assert_eq!(line_paths("x http://h:1/ y"), vec!["/".to_string()]);
    }

    #[test]
    fn the_scripts_byproduct_never_counts_toward_the_score() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("scripts")).unwrap();
        std::fs::write(d.path().join("SKILL.md"), "uses rea doctor").unwrap();
        let frozen = probe::byproduct("x", "rea", "rea scan --deep\n", "ok", "t");
        std::fs::write(d.path().join("scripts/x.sh"), &frozen).unwrap();
        let t = skill_text(d.path());
        assert!(t.contains("rea doctor") && !t.contains("--deep"));
        // a planted look-alike (bad sha) is ordinary text
        std::fs::write(d.path().join("scripts/x.sh"), frozen.replace("--deep", "--deeper")).unwrap();
        assert!(skill_text(d.path()).contains("--deeper"));
    }

    /// Golden check on real data (run by hand on a copy, read-only):
    /// SB_GOLDEN_ROOT=<workspaces root holding .skill-library>
    /// SB_GOLDEN_OUT=<dir> cargo test golden_coverage_dump -- --ignored
    /// writes every saved surface's coverage JSON and markdown, computed
    /// exactly as `all()` does but with items kept. Run once on the base
    /// build and once on this build, then diff the two folders.
    #[test]
    #[ignore]
    fn golden_coverage_dump() {
        let (Ok(root), Ok(out)) = (std::env::var("SB_GOLDEN_ROOT"), std::env::var("SB_GOLDEN_OUT")) else { return };
        let root = std::path::PathBuf::from(root);
        std::fs::create_dir_all(&out).unwrap();
        let rep = root.join(miner::lib_dir()).join(REPORTS);
        for e in std::fs::read_dir(&rep).unwrap().flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if let Some(slug) = n.strip_suffix(".surface.json") {
                let c = compute(&root, slug);
                std::fs::write(format!("{out}/{slug}.coverage.json"), serde_json::to_string_pretty(&c).unwrap()).unwrap();
                std::fs::write(format!("{out}/{slug}.coverage.md"), markdown(&c)).unwrap();
            }
        }
    }
}
