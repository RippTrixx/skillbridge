//! GAP LOOP (REPLAY `gap_loop`, spec v3): turn the coverage gaps of a
//! shadow library into TARGETED veins, with no model.
//!
//! Every surface item ends a run in one of four states:
//! - `proven`: a proven wet and a proven dry skill cover it;
//! - `unreachable`: it failed `MAX_TRIES` targeted tries, or the need of the
//!   skills that cover it is one no box here can meet (`UNREACHABLE`);
//! - `not-cartridge`: a "shipped" skill that is really SkillBridge's own
//!   library skill mirrored into the cartridge's Quick Load cache
//!   (`.dos/skills/...`), detected by its path;
//! - `open`: everything else, the gaps the loop still works on.
//!
//! Gap veins come only from the cartridge's saved surface (the coverage
//! items and the surface's own veins). They are mined through the normal
//! wet -> dry -> prove pipeline; only SkillBridge's verify sets a status.
//! The retire states live in the shadow's mastery state (`<slug>.mastery.json`),
//! never in a skill's front matter.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::sandbox::coverage::{Coverage, Item, Surface};
use super::Vein;

/// Targeted tries before an item is retired as unreachable.
pub const MAX_TRIES: u32 = 2;
/// Default most gap veins (wet + dry) mined per pass.
pub const DEFAULT_VEINS_PER_PASS: usize = 40;
/// Shipped items under this path are SkillBridge's own library skills,
/// mirrored into the cartridge's Quick Load cache.
pub const MIRROR_PREFIX: &str = ".dos/skills/";
/// The vein kind of a targeted dry vein (a wet skill plus the items its dry
/// skills must cover). The normal dry lens uses `wet`.
pub const GAP_DRY_KIND: &str = "gap-wet";

pub const ST_OPEN: &str = "open";
pub const ST_PROVEN: &str = "proven";
pub const ST_UNREACHABLE: &str = "unreachable";
pub const ST_NOT_CARTRIDGE: &str = "not-cartridge";
pub const NOT_CARTRIDGE_REASON: &str = "not-cartridge: SkillBridge library mirror in .dos/skills (Quick Load cache)";

/// One surface item's gap record.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct GapRec {
    pub kind: String,
    /// What it lacked when last seen: no-skill | wet-only | dry-only | unproven.
    #[serde(default)]
    pub need: String,
    #[serde(default)]
    pub tries: u32,
    /// open | proven | unreachable | not-cartridge
    pub state: String,
    #[serde(default)]
    pub reason: String,
    /// The gap vein (path) that last targeted it ("reprove" for a re-prove).
    #[serde(default)]
    pub vein: String,
    #[serde(default)]
    pub last_pass: usize,
    /// REPLAY `intent_loop` only (absent otherwise): the concrete failure of
    /// the intent that last targeted it, the retire reason once it is out of tries.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fail: String,
}

/// One pass of the gap loop.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct GapPassRow {
    pub pass: usize,
    pub open_before: usize,
    pub wet_veins: usize,
    pub dry_veins: usize,
    pub reprove: usize,
    pub targeted: usize,
    pub open_after: usize,
    pub proven_after: usize,
    pub unreachable_after: usize,
    pub not_cartridge_after: usize,
    #[serde(default)]
    pub stop: String,
}

/// The gap list and try counts, saved in the shadow so a run resumes.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct GapState {
    /// "<kind>:<id>" -> record.
    pub items: BTreeMap<String, GapRec>,
    /// Items targeted by the pass in progress (tries are counted once its
    /// mining finished; a run stopped before that leaves them uncounted).
    #[serde(default)]
    pub pending: Vec<String>,
    #[serde(default)]
    pub passes: Vec<GapPassRow>,
}

/// The veins one targeted mining run mines instead of the prospected ones
/// (set by the gap loop for that run only, in a shadow library).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GapTargets {
    pub wet: Vec<Vein>,
    pub dry: Vec<Vein>,
}

impl GapState {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.pending.is_empty() && self.passes.is_empty()
    }
}

/// What the loop knows about a library skill.
#[derive(Debug, Clone, Default)]
pub struct SkInfo {
    pub status: String,
    pub note: String,
    pub vein: String,
}

pub fn key(i: &Item) -> String {
    format!("{}:{}", i.kind, i.id)
}

/// What an item lacks: None when proven.
pub fn need_of(i: &Item) -> Option<&'static str> {
    if i.proven {
        return None;
    }
    Some(match (i.wet.is_empty(), i.dry.is_empty()) {
        (true, true) => "no-skill",
        (false, true) => "wet-only",
        (true, false) => "dry-only",
        (false, false) => "unproven",
    })
}

/// A shipped item that is SkillBridge's own library mirror (by path).
pub fn is_mirror(i: &Item) -> bool {
    i.kind == "shipped" && i.title.trim_start_matches("./").starts_with(MIRROR_PREFIX)
}

fn proven_status(s: &str) -> bool {
    s == "pass" || s == "shipped"
}

/// Why an item can't be proven here, from the needs of the skills that
/// cover it: a side (wet or dry) with no proven skill whose skills all need
/// something on the UNREACHABLE list, or a gap vein whose every skill does.
pub fn unreachable_reason(i: &Item, rec: Option<&GapRec>, sk: &HashMap<String, SkInfo>, unreachable: &dyn Fn(&str) -> bool) -> Option<String> {
    let blocked = |side: &[String]| -> Option<String> {
        if side.is_empty() || side.iter().any(|n| sk.get(n).is_some_and(|k| proven_status(&k.status))) {
            return None;
        }
        let notes: Vec<&SkInfo> = side.iter().filter_map(|n| sk.get(n)).collect();
        if notes.len() == side.len() && notes.iter().all(|k| k.status == "needs" && unreachable(&k.note)) {
            return notes.first().map(|k| format!("needs: {}", k.note));
        }
        None
    };
    if let Some(r) = blocked(&i.wet).or_else(|| blocked(&i.dry)) {
        return Some(r);
    }
    let v = rec.map(|r| r.vein.as_str()).unwrap_or("");
    if !v.is_empty() && v != "reprove" {
        let from: Vec<&SkInfo> = sk.values().filter(|k| k.vein == v).collect();
        if !from.is_empty() && from.iter().all(|k| (k.status == "needs" || k.status == "fail") && unreachable(&k.note)) {
            return Some(format!("needs: {}", from[0].note));
        }
    }
    None
}

/// Bring the gap list up to date with a fresh score: proven items, the
/// library mirror, needs no box meets, and items out of tries.
#[cfg(test)]
pub fn refresh(st: &mut GapState, c: &Coverage, sk: &HashMap<String, SkInfo>, unreachable: &dyn Fn(&str) -> bool, pass: usize) {
    refresh_with(st, c, sk, unreachable, pass, MAX_TRIES);
}

/// `refresh` with the run's own try limit (REPLAY `gap_max_tries`).
pub fn refresh_with(st: &mut GapState, c: &Coverage, sk: &HashMap<String, SkInfo>, unreachable: &dyn Fn(&str) -> bool, pass: usize, max_tries: u32) {
    let max_tries = max_tries.max(1);
    for i in &c.items {
        let k = key(i);
        let rec = st.items.entry(k).or_insert_with(|| GapRec { kind: i.kind.clone(), state: ST_OPEN.into(), ..Default::default() });
        rec.kind = i.kind.clone();
        if i.proven {
            rec.state = ST_PROVEN.into();
            rec.reason.clear();
            rec.need.clear();
            rec.fail.clear();
            continue;
        }
        rec.need = need_of(i).unwrap_or("").into();
        if is_mirror(i) {
            rec.state = ST_NOT_CARTRIDGE.into();
            rec.reason = NOT_CARTRIDGE_REASON.into();
            continue;
        }
        if rec.state == ST_UNREACHABLE {
            continue;
        }
        if let Some(r) = unreachable_reason(i, Some(rec), sk, unreachable) {
            rec.state = ST_UNREACHABLE.into();
            rec.reason = r;
            rec.last_pass = pass;
            continue;
        }
        if rec.tries >= max_tries {
            // Name what still blocks it: the first unproven skill and its status.
            let blocker = i.wet.iter().chain(i.dry.iter()).filter_map(|n| sk.get(n).map(|k| (n, k))).find(|(_, k)| !proven_status(&k.status)).map(|(n, k)| format!("; {n}: {}{}", k.status, if k.note.is_empty() { String::new() } else { format!(" ({})", k.note) })).unwrap_or_default();
            rec.state = ST_UNREACHABLE.into();
            rec.reason = if rec.fail.is_empty() { format!("failed {} targeted tries (still {}{blocker})", rec.tries, rec.need) } else { format!("{} (failed {} targeted tries, still {})", rec.fail, rec.tries, rec.need) };
            rec.last_pass = pass;
            continue;
        }
        rec.state = ST_OPEN.into();
    }
    // A flag of a command retired as unreachable can't be run either: it
    // inherits the retire (a gap vein for it would spend the model for nothing).
    let cmd_reason: HashMap<String, String> = c.items.iter().filter(|i| i.kind == "command").filter_map(|i| st.items.get(&key(i)).filter(|r| r.state == ST_UNREACHABLE).map(|r| (i.id.clone(), r.reason.clone()))).collect();
    if cmd_reason.is_empty() {
        return;
    }
    for i in c.items.iter().filter(|i| i.kind == "flag" && !i.proven) {
        let Some(p) = i.id.rfind(" --") else { continue };
        let Some(why) = cmd_reason.get(&i.id[..p]) else { continue };
        if let Some(rec) = st.items.get_mut(&key(i)) {
            if rec.state == ST_OPEN {
                rec.state = ST_UNREACHABLE.into();
                rec.reason = format!("its command is unreachable ({why})");
                rec.last_pass = pass;
            }
        }
    }
}

/// After a pass's targeted mining: every targeted item still unproven used
/// one try. Clears the pending list.
#[cfg(test)]
pub fn count_tries(st: &mut GapState, c: &Coverage) {
    let proven: BTreeSet<String> = c.items.iter().filter(|i| i.proven).map(key).collect();
    for k in std::mem::take(&mut st.pending) {
        if proven.contains(&k) {
            continue;
        }
        if let Some(r) = st.items.get_mut(&k) {
            r.tries += 1;
        }
    }
}

/// After a pass's targeted work, even one cut short by the usage limit or a
/// stop: a targeted item still unproven used one try when its work really
/// ran. `done`: gap veins whose whole mining run finished (wet, dry, prove);
/// `partial`: veins whose wet batch ran in a run that was cut short, which
/// count only for items still missing a wet skill (their dry side never got
/// its turn); `reprove_done`: the re-prove batch ran. Veins that never ran
/// count no try and are planned again. Clears the pending list.
pub fn count_tries_ran(st: &mut GapState, c: &Coverage, done: &BTreeSet<String>, partial: &BTreeSet<String>, reprove_done: bool) {
    let by_key: HashMap<String, &Item> = c.items.iter().map(|i| (key(i), i)).collect();
    for k in std::mem::take(&mut st.pending) {
        let Some(i) = by_key.get(&k) else { continue };
        if i.proven {
            continue;
        }
        let Some(r) = st.items.get_mut(&k) else { continue };
        let used = if r.vein == "reprove" {
            reprove_done
        } else if done.contains(&r.vein) {
            true
        } else {
            partial.contains(&r.vein) && i.wet.is_empty()
        };
        if used {
            r.tries += 1;
        }
    }
}

/// REPLAY `intent_loop`: the pending items an intent targeted use one try
/// per session that ran to an end (an intent that passed uses one; a cut
/// session uses none), and a failed intent's reason is kept for the retire.
/// They leave the pending list; `count_tries_ran` then counts the rest.
/// `recs`: vein path -> (sessions, outcome, retire reason).
pub fn count_tries_intents(st: &mut GapState, c: &Coverage, recs: &BTreeMap<String, (u32, String, String)>) -> usize {
    let by_key: HashMap<String, &Item> = c.items.iter().map(|i| (key(i), i)).collect();
    let mut rest = vec![];
    let mut n = 0;
    for k in std::mem::take(&mut st.pending) {
        let vein = st.items.get(&k).map(|r| r.vein.clone()).unwrap_or_default();
        let Some((attempts, outcome, fail)) = recs.get(&vein) else {
            rest.push(k);
            continue;
        };
        n += 1;
        let Some(i) = by_key.get(&k) else { continue };
        if i.proven {
            continue;
        }
        let Some(r) = st.items.get_mut(&k) else { continue };
        r.tries += if outcome == "pass" { (*attempts).min(1) } else { *attempts };
        if outcome == "fail" && !fail.is_empty() {
            r.fail = fail.clone();
        }
    }
    st.pending = rest;
    n
}

/// Once on resume (REPLAY `gap_backfill`): the last gap pass ended on the
/// usage limit before tries were recorded. Its targeted items whose wet vein
/// is in `ran` (the wet veins-done list) and that still have no wet skill
/// get that pass's try. Returns how many.
pub fn backfill_tries(st: &mut GapState, c: &Coverage, ran: &BTreeSet<String>) -> usize {
    let Some(last) = st.passes.last().map(|r| r.pass) else { return 0 };
    let by_key: HashMap<String, &Item> = c.items.iter().map(|i| (key(i), i)).collect();
    let mut n = 0;
    for (k, r) in st.items.iter_mut() {
        if r.state != ST_OPEN || r.tries != 0 || r.last_pass != last || !ran.contains(&r.vein) {
            continue;
        }
        if by_key.get(k).is_some_and(|i| !i.proven && i.wet.is_empty()) {
            r.tries = 1;
            n += 1;
        }
    }
    n
}

/// The plan's veins in mining runs of at most `n` veins each (wet first,
/// then dry); 0 keeps them in one run (as before).
pub fn chunks(p: &GapPlan, n: usize) -> Vec<GapTargets> {
    let all: Vec<(bool, &Vein)> = p.wet.iter().map(|v| (false, v)).chain(p.dry.iter().map(|v| (true, v))).collect();
    if all.is_empty() {
        return vec![];
    }
    let size = if n == 0 { all.len() } else { n };
    all.chunks(size).map(|ch| GapTargets { wet: ch.iter().filter(|x| !x.0).map(|x| x.1.clone()).collect(), dry: ch.iter().filter(|x| x.0).map(|x| x.1.clone()).collect() }).collect()
}

/// (open, proven, unreachable, not-cartridge) over the scored items.
pub fn counts(st: &GapState, c: &Coverage) -> (usize, usize, usize, usize) {
    let mut n = (0, 0, 0, 0);
    for i in &c.items {
        match st.items.get(&key(i)).map(|r| r.state.as_str()) {
            _ if i.proven => n.1 += 1,
            Some(ST_UNREACHABLE) => n.2 += 1,
            Some(ST_NOT_CARTRIDGE) => n.3 += 1,
            _ => n.0 += 1,
        }
    }
    n
}

/// Retired items by key: (state, reason), for the coverage report overlay.
pub fn retired(st: &GapState) -> BTreeMap<String, (String, String)> {
    st.items.iter().filter(|(_, r)| r.state == ST_UNREACHABLE || r.state == ST_NOT_CARTRIDGE).map(|(k, r)| (k.clone(), (r.state.clone(), r.reason.clone()))).collect()
}

/// This pass's targeted work.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GapPlan {
    /// Wet veins (command / flags of one command / shipped skill / file).
    pub wet: Vec<Vein>,
    /// Dry veins: one per wet skill, with the items its dry skills must cover.
    pub dry: Vec<Vein>,
    /// Skills of "both, unproven" items: re-proved (no model), then FIX.
    pub reprove: Vec<String>,
    /// Item keys this pass targets, and the vein that targets each.
    pub targeted: BTreeMap<String, String>,
}

/// One command's wet gap: the command itself, its flags, the dry skills
/// already using it, and the item keys.
#[derive(Default)]
struct CmdGap {
    no_wet: bool,
    flags: Vec<String>,
    dry: Vec<String>,
    items: Vec<String>,
}

struct Cand {
    vein: Vein,
    dry: bool,
    order: u8,
    items: Vec<String>,
    /// Probe items with run-and-observe evidence go first.
    obs: bool,
}

/// Probe stage: one owner's or one group's probe gaps.
#[derive(Default)]
struct ProbeGap {
    kind: String,
    /// (id, top evidence src)
    ids: Vec<(String, String)>,
    /// flags folded into a bin / script vein
    flags: Vec<String>,
    items: Vec<String>,
    obs: bool,
    title: String,
}

fn is_probe(i: &Item) -> bool {
    i.origin.as_deref() == Some("probe")
}

fn top_src(i: &Item) -> String {
    i.evidence.first().map(|e| e.src.clone()).unwrap_or_default()
}

/// Gap list -> targeted veins, with no model. At most `cap` veins (wet + dry);
/// items with fewer tries go first.
pub fn plan(c: &Coverage, s: &Surface, st: &GapState, sk: &HashMap<String, SkInfo>, cap: usize) -> GapPlan {
    let open: Vec<&Item> = c.items.iter().filter(|i| !i.proven && st.items.get(&key(i)).is_none_or(|r| r.state == ST_OPEN) && !is_mirror(i)).collect();
    let cmd_desc: HashMap<&str, &str> = c.items.iter().filter(|i| i.kind == "command").map(|i| (i.id.as_str(), i.title.as_str())).collect();
    let mut by_cmd: BTreeMap<String, CmdGap> = BTreeMap::new();
    // Flag veins: vein path -> (its flag group, the group's open flags).
    let mut by_group: BTreeMap<String, (crate::sandbox::coverage::FlagGroup, CmdGap)> = BTreeMap::new();
    // wet skill -> items its dry skills must cover
    let mut by_wet: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
    let mut other: Vec<Cand> = vec![];
    let mut reprove: BTreeSet<String> = BTreeSet::new();
    let mut reprove_items: Vec<String> = vec![];
    // Probe stage: bin / script owners and per-kind groups (BTreeMap: stable order).
    let probe_bins: BTreeSet<&str> = c.items.iter().filter(|i| i.kind == "bin" && is_probe(i)).map(|i| i.id.as_str()).collect();
    let probe_scripts: BTreeSet<&str> = c.items.iter().filter(|i| i.kind == "script" && is_probe(i)).map(|i| i.id.as_str()).collect();
    let mut by_probe: BTreeMap<String, ProbeGap> = BTreeMap::new();
    let pick_wet = |i: &Item| -> String { i.wet.iter().find(|n| sk.get(*n).is_some_and(|k| proven_status(&k.status))).unwrap_or(&i.wet[0]).clone() };
    for i in &open {
        let k = key(i);
        let need = need_of(i).unwrap_or("");
        match need {
            "unproven" => {
                // A `reference` skill (docs only, no scripts) re-tests as
                // `reference` every time: re-proving it is wasted box time.
                let names: Vec<String> = i.wet.iter().chain(i.dry.iter()).filter(|n| sk.get(*n).is_some_and(|x| !proven_status(&x.status) && x.status != "fail" && x.status != "needs" && x.status != "reference")).cloned().collect();
                reprove.extend(names);
                reprove_items.push(k);
            }
            "wet-only" => {
                let e = by_wet.entry(pick_wet(i)).or_default();
                e.0.push(i.id.clone());
                e.1.push(k);
            }
            _ if is_probe(i) && i.kind != "command" => {
                let obs = i.evidence.iter().any(|e| e.probe == "P7" && e.excerpt.starts_with("observed"));
                if i.kind == "flag" {
                    let (owner, f) = crate::sandbox::probe::flag_owner(&i.id);
                    let gkind = if probe_bins.contains(owner) { "bin" } else if probe_scripts.contains(owner) || owner.contains('/') { "script" } else { "command" };
                    if gkind == "command" {
                        let e = by_cmd.entry(owner.to_string()).or_default();
                        e.flags.push(f.to_string());
                        e.dry.extend(i.dry.iter().cloned());
                        e.items.push(k);
                        continue;
                    }
                    let e = by_probe.entry(format!("{gkind}\u{1}{owner}")).or_insert_with(|| ProbeGap { kind: gkind.into(), ..Default::default() });
                    e.flags.push(f.to_string());
                    e.items.push(k);
                    e.obs |= obs;
                    continue;
                }
                let g = crate::sandbox::probe::group_of(&i.kind, &i.id);
                let e = by_probe.entry(format!("{}\u{1}{g}", i.kind)).or_insert_with(|| ProbeGap { kind: i.kind.clone(), ..Default::default() });
                if i.kind == "bin" || i.kind == "script" {
                    e.title = format!("{} ({})", i.title, top_src(i));
                }
                e.ids.push((i.id.clone(), top_src(i)));
                e.items.push(k);
                e.obs |= obs;
            }
            _ => match i.kind.as_str() {
                "command" => {
                    let e = by_cmd.entry(i.id.clone()).or_default();
                    e.no_wet = true;
                    e.dry.extend(i.dry.iter().cloned());
                    e.items.push(k);
                }
                "flag" => {
                    let Some(p) = i.id.rfind(" --") else { continue };
                    // A flag of a subcommand-less command: its flag group's vein.
                    if let Some(g) = s.flag_groups.iter().find(|g| g.bin == i.id[..p] && g.flags.iter().any(|f| f == &i.id[p + 1..])) {
                        let e = by_group.entry(g.vein_path()).or_insert_with(|| (g.clone(), CmdGap::default()));
                        e.1.flags.push(i.id[p + 1..].to_string());
                        e.1.dry.extend(i.dry.iter().cloned());
                        e.1.items.push(k);
                        continue;
                    }
                    let e = by_cmd.entry(i.id[..p].to_string()).or_default();
                    e.flags.push(i.id[p + 1..].to_string());
                    e.dry.extend(i.dry.iter().cloned());
                    e.items.push(k);
                }
                "shipped" => {
                    let path = i.title.clone();
                    let mut t = format!("{}: GAP: no wet skill for this shipped skill yet. Run its own steps in the box and write the wet skill behind them", i.id);
                    if !i.dry.is_empty() {
                        t.push_str(&format!(" (dry skill(s) already use it: {})", i.dry.join(", ")));
                    }
                    other.push(Cand { vein: Vein { kind: "shipped-skill".into(), path, title: t }, dry: false, order: 2, items: vec![k], obs: false });
                }
                _ => {
                    // file items: the surface's own vein for that path.
                    let kind = s.veins.iter().find(|v| v.path == i.id).map(|v| v.kind.clone()).unwrap_or_else(|| "docs".into());
                    let t = format!("{}{}GAP: no {} skill covers this file yet", i.title, if i.title.is_empty() { "" } else { ". " }, if need == "dry-only" { "wet" } else { "wet or dry" });
                    other.push(Cand { vein: Vein { kind, path: i.id.clone(), title: t }, dry: false, order: 3, items: vec![k], obs: false });
                }
            },
        }
    }
    let mut cands: Vec<Cand> = vec![];
    for (cmd, CmdGap { no_wet, mut flags, mut dry, items }) in by_cmd {
        let desc = cmd_desc.get(cmd.as_str()).copied().unwrap_or("");
        let mut t = format!("`{cmd} --help`: {desc}");
        if no_wet {
            t.push_str(" GAP: no wet skill covers this command yet.");
        }
        flags.sort();
        flags.dedup();
        if !flags.is_empty() {
            t.push_str(&format!(" GAP: flags no wet skill covers yet (mine skills that use each one, run in the box): {}.", flags.join(", ")));
        }
        dry.sort();
        dry.dedup();
        if !dry.is_empty() {
            t.push_str(&format!(" Dry skill(s) already use it with no wet skill behind them: {}.", dry.join(", ")));
        }
        cands.push(Cand { vein: Vein { kind: "command".into(), path: cmd, title: t }, dry: false, order: 0, items, obs: false });
    }
    for (path, (g, CmdGap { mut flags, mut dry, items, .. })) in by_group {
        flags.sort();
        flags.dedup();
        let mut t = format!("{}. GAP: flags no wet skill covers yet (mine skills that use each one, run in the box): {}.", g.vein().title, flags.join(", "));
        dry.sort();
        dry.dedup();
        if !dry.is_empty() {
            t.push_str(&format!(" Dry skill(s) already use it with no wet skill behind them: {}.", dry.join(", ")));
        }
        cands.push(Cand { vein: Vein { kind: crate::sandbox::coverage::FLAG_VEIN_KIND.into(), path, title: t }, dry: false, order: 0, items, obs: false });
    }
    for (wet, (ids, items)) in by_wet {
        let list: Vec<String> = ids.iter().map(|x| format!("`{x}`")).collect();
        cands.push(Cand { vein: Vein { kind: GAP_DRY_KIND.into(), path: format!("wet:{wet}"), title: list.join(", ") }, dry: true, order: 1, items, obs: false });
    }
    cands.extend(other);
    cands.extend(probe_cands(by_probe));
    let tries = |c: &Cand| c.items.iter().map(|k| st.items.get(k).map(|r| r.tries).unwrap_or(0)).min().unwrap_or(0);
    cands.sort_by(|a, b| tries(a).cmp(&tries(b)).then(b.obs.cmp(&a.obs)).then(a.order.cmp(&b.order)).then(a.vein.path.cmp(&b.vein.path)));
    cands.truncate(cap);
    let mut p = GapPlan::default();
    for c in cands {
        for k in &c.items {
            p.targeted.insert(k.clone(), c.vein.path.clone());
        }
        if c.dry {
            p.dry.push(c.vein);
        } else {
            p.wet.push(c.vein);
        }
    }
    for k in reprove_items {
        p.targeted.insert(k, "reprove".into());
    }
    p.reprove = reprove.into_iter().collect();
    p
}

/// Probe gaps -> wet veins (`probe:<kind>`), grouped per bin / script /
/// MCP server, per endpoint path prefix (12 per vein), per env family or
/// config section (15 per vein), per UI section (12 per vein). The title
/// names every item and where the source shows it, so the miner reads it.
fn probe_cands(by: BTreeMap<String, ProbeGap>) -> Vec<Cand> {
    use crate::sandbox::probe::{CONFIG_PER_VEIN, ENDPOINTS_PER_VEIN, UI_PER_VEIN};
    let mut out = vec![];
    for (key, g) in by {
        let group = key.split_once('\u{1}').map(|x| x.1.to_string()).unwrap_or_default();
        let mut flags = g.flags.clone();
        flags.sort();
        flags.dedup();
        match g.kind.as_str() {
            "bin" | "script" => {
                let what = if g.kind == "bin" { "program (entry point)" } else { "script" };
                let mut t = if g.ids.is_empty() { format!("`{group}`: {what}.") } else { format!("`{group}`: {what}{}. GAP: no wet skill runs it yet.", if g.title.trim().is_empty() { String::new() } else { format!(" {}", g.title.trim()) }) };
                if !flags.is_empty() {
                    t.push_str(&format!(" GAP: options no wet skill uses yet (mine skills that use each one, run in the box): {}.", flags.join(", ")));
                }
                out.push(Cand { vein: Vein { kind: format!("probe:{}", g.kind), path: group, title: t }, dry: false, order: 4, items: g.items, obs: g.obs });
            }
            kind => {
                let cap = match kind {
                    "endpoint" => ENDPOINTS_PER_VEIN,
                    "config" => CONFIG_PER_VEIN,
                    "ui" => UI_PER_VEIN,
                    _ => usize::MAX,
                };
                let mut pairs: Vec<((String, String), String)> = g.ids.into_iter().zip(g.items).collect();
                pairs.sort();
                let chunks: Vec<&[((String, String), String)]> = pairs.chunks(cap.max(1)).collect();
                let n = chunks.len();
                for (ci, ch) in chunks.into_iter().enumerate() {
                    let list: Vec<String> = ch.iter().map(|((id, src), _)| if src.is_empty() { format!("`{id}`") } else { format!("`{id}` ({src})") }).collect();
                    let what = match kind {
                        "endpoint" => "HTTP endpoints the program serves",
                        "config" => "config keys / environment variables the program reads",
                        "mcp-tool" => "MCP tools the program's MCP server offers",
                        "ui" => "UI pages the program serves",
                        _ => "surface items",
                    };
                    let t = format!("{what} (found in its source by SkillBridge's probe). GAP: no skill covers these yet; mine skills that use each one, run in the box: {}.", list.join(", "));
                    let path = if n > 1 { format!("{group}#{}", ci + 1) } else { group.clone() };
                    out.push(Cand { vein: Vein { kind: format!("probe:{kind}"), path, title: t }, dry: false, order: 4, items: ch.iter().map(|(_, k)| k.clone()).collect(), obs: g.obs });
                }
            }
        }
    }
    out
}

/// Mark this plan's items as targeted (pending until its mining finished).
pub fn mark_targeted(st: &mut GapState, p: &GapPlan, pass: usize) {
    st.pending = p.targeted.keys().cloned().collect();
    for (k, v) in &p.targeted {
        if let Some(r) = st.items.get_mut(k) {
            r.vein = v.clone();
            r.last_pass = pass;
        }
    }
}

/// The stop rule: no open gaps, a pass that gained too little, or Claude's
/// usage limit. `gain` is None before the pass ran.
pub fn stop_reason(open: usize, gain: Option<f64>, min_gain: f64, usage_limit: bool) -> Option<String> {
    if usage_limit {
        return Some("Claude usage limit (the gap list and tries are saved; the next run resumes)".into());
    }
    if open == 0 {
        return Some("no open gaps".into());
    }
    match gain {
        Some(g) if g < min_gain => Some(format!("pass gained {g:.1} proven points (< {min_gain})")),
        _ => None,
    }
}

/// The gap report: proven / unreachable / not-cartridge / open per kind,
/// and every retired item with its reason.
pub fn report_md(slug: &str, st: &GapState, c: &Coverage) -> String {
    let mut m = format!("# Gap loop: {slug}\n\n{} surface items (the score's denominator, unchanged). Retired items don't count as open gaps.\n\n| kind | items | proven | unreachable | not-cartridge | open |\n|---|---|---|---|---|---|\n", c.total);
    let mut kinds: Vec<&str> = vec![];
    for i in &c.items {
        if !kinds.contains(&i.kind.as_str()) {
            kinds.push(&i.kind);
        }
    }
    for kd in &kinds {
        let sub = Coverage { items: c.items.iter().filter(|i| i.kind == *kd).cloned().collect(), ..Default::default() };
        let (o, p, u, n) = counts(st, &sub);
        m.push_str(&format!("| {kd} | {} | {p} | {u} | {n} | {o} |\n", sub.items.len()));
    }
    let (o, p, u, n) = counts(st, c);
    m.push_str(&format!("| **all** | {} | {p} | {u} | {n} | {o} |\n", c.items.len()));
    if let Some(r) = st.passes.last() {
        if !r.stop.is_empty() {
            m.push_str(&format!("\nStopped after pass {}: {}\n", r.pass, r.stop));
        }
    }
    m.push_str("\n## Passes\n\n| pass | open before | wet veins | dry veins | re-proved skills | items targeted | open after | proven | unreachable | not-cartridge |\n|---|---|---|---|---|---|---|---|---|---|\n");
    for r in &st.passes {
        m.push_str(&format!("| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n", r.pass, r.open_before, r.wet_veins, r.dry_veins, r.reprove, r.targeted, r.open_after, r.proven_after, r.unreachable_after, r.not_cartridge_after));
    }
    let scored: BTreeSet<String> = c.items.iter().filter(|i| !i.proven).map(key).collect();
    for (state, head) in [(ST_UNREACHABLE, "Unreachable"), (ST_NOT_CARTRIDGE, "Not cartridge")] {
        let rows: Vec<(&String, &GapRec)> = st.items.iter().filter(|(k, r)| r.state == state && scored.contains(*k)).collect();
        m.push_str(&format!("\n## {head} ({})\n\n| item | reason | tries |\n|---|---|---|\n", rows.len()));
        for (k, r) in rows {
            m.push_str(&format!("| `{}` | {} | {} |\n", k.replace('|', "/"), r.reason.replace('|', "/"), r.tries));
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(kind: &str, id: &str, title: &str, wet: &[&str], dry: &[&str], proven: bool) -> Item {
        Item { kind: kind.into(), id: id.into(), title: title.into(), wet: wet.iter().map(|s| s.to_string()).collect(), dry: dry.iter().map(|s| s.to_string()).collect(), proven, ..Default::default() }
    }

    fn cov(items: Vec<Item>) -> Coverage {
        Coverage { slug: "rea".into(), scanned: true, total: items.len(), items, ..Default::default() }
    }

    /// Flag veins: the open flags of a subcommand-less command are planned
    /// as their flag group's vein (kind `flags`), one per group; a command's
    /// flags keep the command path.
    #[test]
    fn flag_group_gaps_are_planned_per_group() {
        use crate::sandbox::coverage::{make_flag_groups, FLAG_VEIN_KIND};
        let all: Vec<String> = ["--model", "--dtypes", "--seed", "--n-trials"].iter().map(|x| x.to_string()).collect();
        let groups = make_flag_groups("tune", &all, vec![("Model".into(), all[..2].to_vec()), ("Run".into(), all[2..].to_vec())], "model");
        let s = Surface { slug: "tune".into(), flag_groups: groups, ..Default::default() };
        let mut items: Vec<Item> = all.iter().map(|f| it("flag", &format!("tune {f}"), "", &[], &[], false)).collect();
        items[0] = it("flag", "tune --model", "Model", &["w"], &["d"], true);
        items.push(it("flag", "rea scan --deep", "", &[], &[], false));
        let c = cov(items);
        let mut st = GapState::default();
        refresh(&mut st, &c, &HashMap::new(), &|_: &str| false, 1);
        let p = plan(&c, &s, &st, &HashMap::new(), 40);
        let fv: Vec<&Vein> = p.wet.iter().filter(|v| v.kind == FLAG_VEIN_KIND).collect();
        assert_eq!(fv.iter().map(|v| v.path.as_str()).collect::<Vec<_>>(), vec!["flags:tune/model", "flags:tune/run"]);
        let gap = fv[0].title.split("GAP:").nth(1).unwrap();
        assert!(gap.contains("--dtypes") && !gap.contains("--model"), "only the open flags: {}", fv[0].title);
        assert_eq!(p.targeted.get("flag:tune --seed").map(String::as_str), Some("flags:tune/run"));
        assert!(p.wet.iter().any(|v| v.kind == "command" && v.path == "rea scan"), "a command's flag keeps its command vein");
        assert!(!p.wet.iter().any(|v| v.kind == "command" && v.path == "tune"));
    }

    fn sk(v: &[(&str, &str, &str, &str)]) -> HashMap<String, SkInfo> {
        v.iter().map(|(n, s, note, vein)| (n.to_string(), SkInfo { status: s.to_string(), note: note.to_string(), vein: vein.to_string() })).collect()
    }

    fn unr(n: &str) -> bool {
        n.contains("android")
    }

    fn sample() -> (Coverage, HashMap<String, SkInfo>) {
        let c = cov(vec![
            it("command", "rea scan", "Scan a file", &["scan-w"], &["scan-d"], true),
            it("flag", "rea scan --json", "", &["scan-w"], &["scan-d"], true),
            it("flag", "rea scan --deep", "", &[], &[], false),
            it("flag", "rea scan --fast", "", &[], &["scan-d"], false),
            it("flag", "rea scan --x", "", &["scan-w"], &[], false),
            it("command", "rea doctor", "Check gear", &[], &[], false),
            it("flag", "rea doctor --fix", "", &[], &[], false),
            it("command", "rea mcp", "MCP", &["mcp-w"], &["mcp-d"], false),
            it("shipped", "rea-bug-fix", ".agents/skills/rea-bug-fix/SKILL.md", &[], &["fix-d"], false),
            it("shipped", "add-rea-to-my-ai-agent", ".dos/skills/add-rea-to-my-ai-agent/SKILL.md", &[], &["add-rea-to-my-ai-agent"], false),
        ]);
        let s = sk(&[("scan-w", "pass", "", "rea scan"), ("scan-d", "pass", "", "wet:scan-w"), ("mcp-w", "untested", "", "rea mcp"), ("mcp-d", "pass", "", "wet:mcp-w"), ("fix-d", "pass", "", ""), ("add-rea-to-my-ai-agent", "untested", "", "")]);
        (c, s)
    }

    #[test]
    fn gaps_become_targeted_veins_with_flags_grouped_per_command() {
        let (c, sk) = sample();
        let mut st = GapState::default();
        refresh(&mut st, &c, &sk, &unr, 1);
        let p = plan(&c, &Surface::default(), &st, &sk, 40);
        // One wet vein per command: rea doctor (command + its flag), rea scan (both flags lacking wet).
        let cmds: Vec<&Vein> = p.wet.iter().filter(|v| v.kind == "command").collect();
        assert_eq!(cmds.len(), 2, "{:?}", p.wet);
        let doctor = cmds.iter().find(|v| v.path == "rea doctor").unwrap();
        assert!(doctor.title.starts_with("`rea doctor --help`: Check gear") && doctor.title.contains("no wet skill covers this command") && doctor.title.contains("--fix"));
        let scan = cmds.iter().find(|v| v.path == "rea scan").unwrap();
        assert!(scan.title.contains("--deep, --fast") && !scan.title.contains("--json") && !scan.title.contains("--x") && scan.title.contains("scan-d"));
        assert!(!scan.title.contains("no wet skill covers this command"));
        // wet-only flag -> a dry vein from its wet skill
        assert_eq!(p.dry, vec![Vein { kind: GAP_DRY_KIND.into(), path: "wet:scan-w".into(), title: "`rea scan --x`".into() }]);
        // real shipped skill with no wet -> wet vein on its own SKILL.md; the mirror is not targeted
        let sh: Vec<&Vein> = p.wet.iter().filter(|v| v.kind == "shipped-skill").collect();
        assert_eq!(sh.len(), 1);
        assert_eq!(sh[0].path, ".agents/skills/rea-bug-fix/SKILL.md");
        assert!(!p.wet.iter().chain(p.dry.iter()).any(|v| v.path.contains(".dos/skills")));
        // both, unproven -> re-prove its unproven skills
        assert_eq!(p.reprove, vec!["mcp-w".to_string()]);
        assert_eq!(p.targeted.get("command:rea mcp").map(String::as_str), Some("reprove"));
        assert_eq!(p.targeted.get("flag:rea scan --deep").map(String::as_str), Some("rea scan"));
        assert!(!p.targeted.contains_key("shipped:add-rea-to-my-ai-agent"));
        // cap: veins (wet + dry) never exceed it; fewer tries first
        let p1 = plan(&c, &Surface::default(), &st, &sk, 1);
        assert_eq!(p1.wet.len() + p1.dry.len(), 1);
        st.items.get_mut("command:rea doctor").unwrap().tries = 1;
        st.items.get_mut("flag:rea doctor --fix").unwrap().tries = 1;
        let p2 = plan(&c, &Surface::default(), &st, &sk, 1);
        assert_eq!(p2.wet[0].path, "rea scan");
    }

    #[test]
    fn library_mirror_is_not_cartridge_by_path() {
        let (c, sk) = sample();
        let mut st = GapState::default();
        refresh(&mut st, &c, &sk, &unr, 1);
        let r = &st.items["shipped:add-rea-to-my-ai-agent"];
        assert_eq!(r.state, ST_NOT_CARTRIDGE);
        assert_eq!(r.reason, NOT_CARTRIDGE_REASON);
        assert_eq!(st.items["shipped:rea-bug-fix"].state, ST_OPEN);
        assert!(is_mirror(&it("shipped", "x", "./.dos/skills/x/SKILL.md", &[], &[], false)));
        assert!(!is_mirror(&it("shipped", "x", "docs/.dos/skills/x/SKILL.md", &[], &[], false)));
        assert!(!is_mirror(&it("file", "x", ".dos/skills/x/SKILL.md", &[], &[], false)));
        let (o, p, u, n) = counts(&st, &c);
        assert_eq!((o, p, u, n), (7, 2, 0, 1));
        assert_eq!(o + p + u + n, c.total, "the denominator is unchanged");
    }

    #[test]
    fn items_retire_after_two_tries_and_on_unreachable_needs() {
        let (c, mut sk) = sample();
        let mut st = GapState::default();
        refresh(&mut st, &c, &sk, &unr, 1);
        // two passes target everything and nothing gets proven
        for pass in 1..=2 {
            let p = plan(&c, &Surface::default(), &st, &sk, 40);
            mark_targeted(&mut st, &p, pass);
            count_tries(&mut st, &c);
            assert!(st.pending.is_empty());
            refresh(&mut st, &c, &sk, &unr, pass);
            let r = &st.items["command:rea doctor"];
            if pass == 1 {
                assert_eq!((r.tries, r.state.as_str()), (1, ST_OPEN));
            } else {
                assert_eq!((r.tries, r.state.as_str()), (2, ST_UNREACHABLE));
                assert_eq!(r.reason, "failed 2 targeted tries (still no-skill)");
                assert_eq!(st.items["command:rea mcp"].reason, "failed 2 targeted tries (still unproven; mcp-w: untested)");
            }
        }
        // a proven item is never retired; a later proof wins over a retire
        assert_eq!(st.items["command:rea scan"].state, ST_PROVEN);
        let mut c2 = c.clone();
        c2.items.iter_mut().find(|i| i.id == "rea doctor").unwrap().proven = true;
        refresh(&mut st, &c2, &sk, &unr, 3);
        assert_eq!(st.items["command:rea doctor"].state, ST_PROVEN);
        // UNREACHABLE need: the only wet skill needs an android device
        let c3 = cov(vec![it("command", "rea adb", "", &["adb-w"], &[], false), it("command", "rea gpu", "", &[], &[], false)]);
        sk.insert("adb-w".into(), SkInfo { status: "needs".into(), note: "an android device over adb".into(), vein: "rea adb".into() });
        sk.insert("gpu-w".into(), SkInfo { status: "fail".into(), note: "an android emulator".into(), vein: "rea gpu".into() });
        let mut st3 = GapState::default();
        refresh(&mut st3, &c3, &sk, &unr, 1);
        assert_eq!(st3.items["command:rea adb"].state, ST_UNREACHABLE);
        assert_eq!(st3.items["command:rea adb"].reason, "needs: an android device over adb");
        assert_eq!(st3.items["command:rea adb"].tries, 0);
        // a gap vein whose every skill needs the unreachable: retired at once
        assert_eq!(st3.items["command:rea gpu"].state, ST_OPEN);
        st3.items.get_mut("command:rea gpu").unwrap().vein = "rea gpu".into();
        refresh(&mut st3, &c3, &sk, &unr, 2);
        assert_eq!(st3.items["command:rea gpu"].state, ST_UNREACHABLE);
        // retired items are not targeted again
        let p = plan(&c3, &Surface::default(), &st3, &sk, 40);
        assert!(p.wet.is_empty() && p.dry.is_empty() && p.targeted.is_empty());
        assert_eq!(retired(&st3).len(), 2);
        let md = report_md("rea", &st3, &c3);
        assert!(md.contains("| command | 2 | 0 | 2 | 0 | 0 |") && md.contains("needs: an android device over adb"), "{md}");
    }

    #[test]
    fn tries_count_only_targeted_items_still_unproven() {
        let (c, sk) = sample();
        let mut st = GapState::default();
        refresh(&mut st, &c, &sk, &unr, 1);
        st.pending = vec!["command:rea scan".into(), "command:rea doctor".into()];
        count_tries(&mut st, &c);
        assert_eq!(st.items["command:rea scan"].tries, 0);
        assert_eq!(st.items["command:rea doctor"].tries, 1);
        assert_eq!(st.items["flag:rea doctor --fix"].tries, 0);
    }

    #[test]
    fn tries_are_recorded_when_a_pass_ends_on_the_usage_limit() {
        let (c, mut sk) = sample();
        let mut st = GapState::default();
        refresh(&mut st, &c, &sk, &unr, 1);
        let p = plan(&c, &Surface::default(), &st, &sk, 40);
        mark_targeted(&mut st, &p, 1);
        assert!(st.items["command:rea doctor"].last_pass == 1 && st.items["flag:rea scan --deep"].last_pass == 1);
        // The run was cut short after `rea doctor`'s wet batch ran; `rea scan`'s never did.
        let partial: BTreeSet<String> = ["rea doctor".to_string()].into();
        count_tries_ran(&mut st, &c, &BTreeSet::new(), &partial, true);
        assert!(st.pending.is_empty());
        assert_eq!(st.items["command:rea doctor"].tries, 1, "its wet batch ran and still left it with no skill");
        assert_eq!(st.items["flag:rea doctor --fix"].tries, 1);
        assert_eq!(st.items["flag:rea scan --deep"].tries, 0, "its vein never ran");
        assert_eq!(st.items["command:rea mcp"].tries, 1, "the re-prove ran");
        // A wet-only item whose dry side never got its turn counts no try.
        let c2 = cov(vec![it("command", "rea w", "", &["w-w"], &[], false)]);
        let mut st2 = GapState::default();
        refresh(&mut st2, &c2, &sk, &unr, 1);
        st2.items.get_mut("command:rea w").unwrap().vein = "rea w".into();
        st2.pending = vec!["command:rea w".into()];
        count_tries_ran(&mut st2, &c2, &BTreeSet::new(), &["rea w".to_string()].into(), false);
        assert_eq!(st2.items["command:rea w"].tries, 0);
        // A finished run counts it.
        st2.pending = vec!["command:rea w".into()];
        count_tries_ran(&mut st2, &c2, &["rea w".to_string()].into(), &BTreeSet::new(), false);
        assert_eq!(st2.items["command:rea w"].tries, 1);
        // N tries per run: retired at the run's own limit.
        refresh_with(&mut st2, &c2, &sk, &unr, 2, 1);
        assert_eq!(st2.items["command:rea w"].state, ST_UNREACHABLE);
        // reference skills are never re-proved (they re-test as reference).
        sk.insert("mcp-w".into(), SkInfo { status: "reference".into(), note: String::new(), vein: "rea mcp".into() });
        let mut st3 = GapState::default();
        refresh(&mut st3, &c, &sk, &unr, 1);
        let p3 = plan(&c, &Surface::default(), &st3, &sk, 40);
        assert!(p3.reprove.is_empty());
        assert_eq!(p3.targeted.get("command:rea mcp").map(String::as_str), Some("reprove"));
    }

    #[test]
    fn flags_of_an_unreachable_command_are_not_targeted() {
        let c = cov(vec![it("command", "rea adb", "", &["adb-w"], &[], false), it("flag", "rea adb --json", "", &[], &[], false), it("flag", "rea scan --json", "", &[], &[], false)]);
        let s = sk(&[("adb-w", "needs", "an android device", "rea adb")]);
        let mut st = GapState::default();
        refresh(&mut st, &c, &s, &unr, 1);
        assert_eq!(st.items["flag:rea adb --json"].state, ST_UNREACHABLE);
        assert_eq!(st.items["flag:rea adb --json"].reason, "its command is unreachable (needs: an android device)");
        assert_eq!(st.items["flag:rea scan --json"].state, ST_OPEN);
        let p = plan(&c, &Surface::default(), &st, &s, 40);
        assert!(!p.targeted.contains_key("flag:rea adb --json") && p.targeted.contains_key("flag:rea scan --json"));
    }

    #[test]
    fn a_resume_back_fills_the_tries_the_cut_pass_lost() {
        let (c, sk) = sample();
        let mut st = GapState::default();
        refresh(&mut st, &c, &sk, &unr, 1);
        let p = plan(&c, &Surface::default(), &st, &sk, 40);
        mark_targeted(&mut st, &p, 1);
        st.pending.clear(); // what the old build did at the usage limit
        st.passes.push(GapPassRow { pass: 1, ..Default::default() });
        let n = backfill_tries(&mut st, &c, &["rea doctor".to_string(), "wet:scan-w".to_string()].into());
        assert_eq!(n, 2, "rea doctor and its flag; the dry vein's item has a wet skill");
        assert_eq!(st.items["command:rea doctor"].tries, 1);
        assert_eq!(st.items["flag:rea scan --deep"].tries, 0);
        assert_eq!(backfill_tries(&mut st, &c, &["rea doctor".to_string()].into()), 0, "only once");
    }

    #[test]
    fn gap_veins_split_into_mining_runs() {
        let (c, sk) = sample();
        let mut st = GapState::default();
        refresh(&mut st, &c, &sk, &unr, 1);
        let p = plan(&c, &Surface::default(), &st, &sk, 40);
        let n = p.wet.len() + p.dry.len();
        assert_eq!(chunks(&p, 0).len(), 1);
        assert_eq!(chunks(&p, 0)[0], GapTargets { wet: p.wet.clone(), dry: p.dry.clone() });
        let ch = chunks(&p, 1);
        assert_eq!(ch.len(), n);
        assert_eq!(ch.iter().map(|t| t.wet.len() + t.dry.len()).sum::<usize>(), n);
        assert!(chunks(&GapPlan::default(), 3).is_empty());
    }

    #[test]
    fn the_stop_rule() {
        assert_eq!(stop_reason(0, None, 1.0, false).as_deref(), Some("no open gaps"));
        assert!(stop_reason(5, None, 1.0, false).is_none());
        assert!(stop_reason(5, Some(1.0), 1.0, false).is_none());
        assert!(stop_reason(5, Some(0.4), 1.0, false).unwrap().contains("gained 0.4"));
        assert!(stop_reason(5, Some(3.0), 1.0, true).unwrap().contains("usage limit"));
        assert!(stop_reason(0, Some(0.0), 1.0, true).unwrap().contains("usage limit"), "the usage limit is reported first");
    }

    #[test]
    fn gap_state_round_trips_for_resume() {
        let (c, sk) = sample();
        let mut st = GapState::default();
        refresh(&mut st, &c, &sk, &unr, 1);
        let p = plan(&c, &Surface::default(), &st, &sk, 40);
        mark_targeted(&mut st, &p, 1);
        let back: GapState = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
        assert_eq!(back, st);
        assert!(!back.pending.is_empty());
        // an old state file (no gap fields) still loads
        let old: GapState = serde_json::from_str(r#"{"items":{}}"#).unwrap();
        assert!(old.pending.is_empty() && old.passes.is_empty());
    }

    fn pit(kind: &str, id: &str, src: &str, observed: bool) -> Item {
        let mut ev = vec![crate::sandbox::probe::Evidence { probe: "P1".into(), src: src.into(), excerpt: String::new() }];
        if observed {
            ev.push(crate::sandbox::probe::Evidence { probe: "P7".into(), src: "observe:srv".into(), excerpt: "observed: 200".into() });
        }
        Item { kind: kind.into(), id: id.into(), origin: Some("probe".into()), evidence: ev, ..Default::default() }
    }

    #[test]
    fn probe_gaps_are_grouped_per_kind_with_caps() {
        let mut items = vec![];
        for n in 0..30 {
            items.push(pit("endpoint", &format!("GET /api/tasks/x{n:02}"), &format!("server/server.go:{n}"), false));
        }
        items.push(pit("endpoint", "GET /api/health", "server/server.go:900", true));
        for n in 0..20 {
            items.push(pit("config", &format!("env:APP_PG_K{n:02}"), "db/db.go:1", false));
        }
        items.push(pit("bin", "srv", "cmd/srv/main.go", false));
        items.push(pit("flag", "srv -addr", "cmd/srv/main.go:113", false));
        items.push(pit("flag", "srv -data", "cmd/srv/main.go:114", false));
        items.push(pit("script", "scripts/backup.sh", "scripts/backup.sh", false));
        items.push(pit("flag", "scripts/backup.sh -o", "scripts/backup.sh:12", false));
        items.push(pit("mcp-tool", "srv-mcp srv_create_task", "cmd/srv-mcp/tools.go:20", false));
        items.push(pit("ui", "ui:/function/tasks", "web/app/function/tasks/page.tsx", false));
        items.push(pit("command", "srv-bridge list", "cmd/srv-bridge/main.go:3", false));
        items.push(pit("flag", "srv-bridge list -v", "cmd/srv-bridge/main.go:9", false));
        // a help-scan flag keeps the legacy path
        items.push(Item { kind: "flag".into(), id: "rea scan --deep".into(), origin: Some("scan".into()), ..Default::default() });
        let c = cov(items);
        let mut st = GapState::default();
        refresh(&mut st, &c, &HashMap::new(), &unr, 1);
        let p = plan(&c, &Surface::default(), &st, &HashMap::new(), 200);
        let kinds = |k: &str| p.wet.iter().filter(|v| v.kind == k).collect::<Vec<_>>();
        let eps = kinds("probe:endpoint");
        // /api/tasks: 30 -> 12 + 12 + 6; /api/health on its own
        assert_eq!(eps.len(), 4, "{:?}", eps.iter().map(|v| &v.path).collect::<Vec<_>>());
        assert!(eps.iter().any(|v| v.path == "/api/tasks#3"));
        assert!(eps.iter().all(|v| v.title.matches("`GET ").count() <= crate::sandbox::probe::ENDPOINTS_PER_VEIN));
        assert!(eps.iter().find(|v| v.path == "/api/tasks#1").unwrap().title.contains("(server/server.go:0)"));
        // observed evidence first
        assert_eq!(p.wet[0].path, "/api/health");
        assert_eq!(kinds("probe:config").len(), 2);
        let bin = kinds("probe:bin");
        assert_eq!(bin.len(), 1);
        assert!(bin[0].title.contains("-addr, -data") && bin[0].path == "srv");
        let sc = kinds("probe:script");
        assert!(sc.len() == 1 && sc[0].title.contains("-o"));
        assert_eq!(kinds("probe:mcp-tool").len(), 1);
        assert_eq!(kinds("probe:ui").len(), 1);
        // a probe command and its single-dash flag share one command vein
        let cmd = p.wet.iter().find(|v| v.kind == "command" && v.path == "srv-bridge list").unwrap();
        assert!(cmd.title.contains("-v"));
        assert!(p.wet.iter().any(|v| v.kind == "command" && v.path == "rea scan" && v.title.contains("--deep")));
        // every probe item is targeted once
        assert_eq!(p.targeted.len(), c.items.len());
        // the cap holds
        let small = plan(&c, &Surface::default(), &st, &HashMap::new(), 3);
        assert_eq!(small.wet.len() + small.dry.len(), 3);
    }
}
