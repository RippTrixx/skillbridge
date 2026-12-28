//! CARTRIDGE PACKAGE: a plain folder any agent can read to
//! know what a mined program is, when to use it and how, built from the
//! library's proven skills, their `## Prompts` asks (the intent index), the
//! coverage report, the cartridge metadata, its box recipe and run config.
//!
//! `<library>/packages/<slug>/`:
//! - `PURPOSE.md`: what it is, when to use it, when not, what it needs, limits.
//! - `USAGE.md`: install / box recipe, proven run commands, ask -> dry/wet map, examples.
//! - `manifest.json`: the same facts for a machine, with the sha256 of every file.
//! - `skills/<name>/`: byte-for-byte copies of the PROVEN (pass) skills only.
//!
//! Generic (no cartridge is named here), deterministic (the same library
//! gives the same files; only `generated_ms` in the manifest moves), no
//! model call. Read only on the library's skills: it never writes a skill's
//! SKILL.md, metadata or proof, so it cannot touch a status or a proof hash.
//! Written on demand (`sandbox_package`) and, when the cartridge's run config
//! sets `package_after_batch = true`, after each mine/retest batch.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::{kind_of, list_meta, meta, parse_front, status_of, use_when, valid_bench_name, Front, REPORTS, SKILLS};
#[cfg(test)]
use super::LIBRARY_DIR;
use crate::error::Error;
use crate::Result;

/// The library sub-folder packages live in (kept by `migrate`).
pub const PACKAGES: &str = "packages";
/// The manifest's format tag.
pub const FORMAT: &str = "skillbridge-package/1";
pub const PURPOSE_FILE: &str = "PURPOSE.md";
pub const USAGE_FILE: &str = "USAGE.md";
pub const MANIFEST_FILE: &str = "manifest.json";
/// Most entry points listed, "use when" lines, "not for" lines, examples.
const MAX_ENTRYPOINTS: usize = 12;
const MAX_USE_WHEN: usize = 15;
const MAX_NOT_FOR: usize = 10;
const MAX_EXAMPLES: usize = 6;
/// A status group listed with each skill's reason up to this size, names only above.
const MAX_REASONS: usize = 40;
const CLIP: usize = 240;

/// One skill as the package lists it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PkgSkill {
    pub name: String,
    pub kind: String,
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub intents: Vec<String>,
    /// A dry skill's wet skills (`skillbridge-wet`), as named.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub wet: Vec<String>,
    /// Its needs claim (`skillbridge-needs`), and what SkillBridge's verify made of it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub needs: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub needs_check: String,
    /// The proven no-model run command (`skillbridge-run`), from the skill folder.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub run: String,
    /// Why it is not proven (fail / needs / quarantine note).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// Index labels (claims-unexercised, heavy, no-run, ...): read from index.json.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Its intents.md changed since its proof recorded it (`miner::asks_stale`;
    /// informational); absent when no proof recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asks_stale: Option<bool>,
    #[serde(skip)]
    pub use_when: String,
    #[serde(skip)]
    pub description: String,
    #[serde(skip)]
    pub rank: u32,
    #[serde(skip)]
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Pin {
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source_url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub commit: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Needs {
    /// The box recipe (`[sandbox]` in workspace.toml), when the cartridge has one.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub network: String,
    /// The recipe declares a GPU lane (`[sandbox.gpu]`).
    pub gpu_lane: bool,
    /// Hosts the run config lets a box reach.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub net_allow: Vec<String>,
    /// Secret / key NAMES (never values): recipe `secrets` + `keys`, run config `mine_secrets` + `mine_keys`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    /// Generic host class -> the skills whose needs claim names it.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub claimed: BTreeMap<String, Vec<String>>,
    /// Of those, the skills SkillBridge's verify proved without it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub proved_without: Vec<String>,
    /// Needs the run config says no box here can meet.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreachable: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Coverage {
    pub score: f64,
    pub proven_score: f64,
    pub total: u64,
    pub gaps: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Manifest {
    pub format: String,
    pub slug: String,
    /// The library it was built from (`.skill-library` or a shadow).
    pub lib: String,
    pub generated_ms: u64,
    pub cartridge: Pin,
    /// Proven skills, copied into skills/.
    pub skills: Vec<PkgSkill>,
    /// The cartridge's other skills (not copied), by name and status.
    pub not_packaged: Vec<PkgSkill>,
    pub needs: Needs,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    /// Package-relative path -> sha256 of every file but this manifest.
    pub files: BTreeMap<String, String>,
    /// Symlinks inside skill folders that were not copied.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_links: Vec<String>,
}

/// What `write` reports.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Summary {
    pub slug: String,
    pub lib: String,
    pub dir: String,
    pub skills: usize,
    pub not_packaged: usize,
    pub files: usize,
    pub bytes: u64,
    pub manifest_sha256: String,
}

fn clip(s: &str, n: usize) -> String {
    let t = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= n {
        return t;
    }
    let mut o: String = t.chars().take(n).collect();
    o.push('…');
    o
}

fn valid_slug(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && !s.starts_with('.') && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

/// The library folder name to package from: None or the real one, or a shadow.
pub fn lib_name(lib: Option<&str>) -> Result<String> {
    match lib.map(str::trim).filter(|l| !l.is_empty()) {
        None => Ok(super::real_lib()),
        Some(l) if l == super::real_lib() || l == super::LIBRARY_DIR || valid_bench_name(l) => Ok(l.to_string()),
        Some(_) => Err(Error::Other("lib must be .skill-library or a shadow .skill-library-<a-z0-9->".into())),
    }
}

fn toml_at(p: &Path) -> toml::Value {
    std::fs::read_to_string(p).ok().and_then(|t| toml::from_str(&t).ok()).unwrap_or(toml::Value::Table(Default::default()))
}

fn s_at(v: &toml::Value, table: &str, key: &str) -> String {
    v.get(table).and_then(|t| t.get(key)).and_then(|x| x.as_str()).map(|x| x.trim().to_string()).unwrap_or_default()
}

fn list_at(v: Option<&toml::Value>) -> Vec<String> {
    v.and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default()
}

/// Every skill of `slug` in library folder `libp` (read only).
fn skills_of(libp: &Path, slug: &str) -> Vec<PkgSkill> {
    // The saved index (read only): rank and labels per skill; none when absent.
    let rows: BTreeMap<String, (u32, Vec<String>)> = std::fs::read_to_string(libp.join(super::super::skillindex::INDEX_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| {
            v.get("skills").and_then(|s| s.as_object()).map(|o| {
                o.iter()
                    .map(|(k, r)| {
                        let labels = r.get("labels").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).map(str::to_string).collect()).unwrap_or_default();
                        (k.clone(), (r.get("rank").and_then(|x| x.as_u64()).unwrap_or(0) as u32, labels))
                    })
                    .collect()
            })
        })
        .unwrap_or_default();
    let mut v = vec![];
    let Ok(rd) = std::fs::read_dir(libp.join(SKILLS)) else { return v };
    for e in rd.flatten() {
        let dir = e.path();
        if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let Ok(md) = std::fs::read_to_string(dir.join("SKILL.md")) else { continue };
        let f: Front = parse_front(&md);
        if meta(&f, "skillbridge-cartridge").map(str::trim) != Some(slug) {
            continue;
        }
        let folder = e.file_name().to_string_lossy().to_string();
        let status = status_of(&f);
        let kind = kind_of(&f);
        let m = |k: &str| meta(&f, k).unwrap_or("").trim().to_string();
        let note = match status.as_str() {
            "pass" | "shipped" => String::new(),
            "quarantined" => m(super::super::safety::QUARANTINE_KEY),
            _ => {
                let x = m("skillbridge-fail");
                if x.is_empty() {
                    m("skillbridge-needs")
                } else {
                    x
                }
            }
        };
        v.push(PkgSkill {
            name: folder.clone(),
            category: m(super::super::skillindex::CATEGORY_KEY),
            intents: super::super::skillindex::intents_in(&dir, &f.body),
            wet: if kind == "dry" { list_meta(&f, "skillbridge-wet") } else { vec![] },
            needs: m("skillbridge-needs"),
            needs_check: m("skillbridge-needs-check"),
            run: if status == "pass" { m("skillbridge-run") } else { String::new() },
            note,
            use_when: use_when(&f).trim().to_string(),
            description: f.description.trim().to_string(),
            rank: rows.get(&folder).map(|r| r.0).unwrap_or(0),
            labels: rows.get(&folder).map(|r| r.1.clone()).unwrap_or_default(),
            asks_stale: super::asks_stale(&dir),
            dir,
            kind,
            status,
        });
    }
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

fn coverage_of(libp: &Path, slug: &str) -> Option<Coverage> {
    let t = std::fs::read_to_string(libp.join(REPORTS).join(format!("{slug}.coverage.json"))).ok()?;
    let v: serde_json::Value = serde_json::from_str(&t).ok()?;
    Some(Coverage {
        score: v.get("score")?.as_f64()?,
        proven_score: v.get("proven_score").and_then(|x| x.as_f64()).unwrap_or(0.0),
        total: v.get("total").and_then(|x| x.as_u64()).unwrap_or(0),
        gaps: v.get("gaps").and_then(|x| x.as_array()).map(|a| a.len() as u64).unwrap_or(0),
    })
}

/// The generic host classes a needs note names (runconfig::HOST_CLASSES).
fn classes_of(note: &str) -> Vec<&'static str> {
    let l = note.to_lowercase();
    super::super::runconfig::HOST_CLASSES.iter().filter(|(_, ws)| ws.iter().any(|w| l.contains(w))).map(|(c, _)| *c).collect()
}

/// Everything the package says, before any file is written.
pub struct Built {
    pub manifest: Manifest,
    pub purpose: String,
    pub usage: String,
    recipe_setup: String,
    recipe_env: Vec<String>,
    entrypoints: Vec<(String, String, String)>,
}

/// Build the package of `slug` from library folder `lib` under `root` (no writes).
pub fn build(root: &Path, lib: &str, slug: &str, now_ms: u64) -> Result<Built> {
    if !valid_slug(slug) {
        return Err(Error::Other("bad cartridge slug".into()));
    }
    let libp = root.join(lib);
    if !libp.join(SKILLS).is_dir() {
        return Err(Error::Other(format!("no library at {lib}")));
    }
    let all = skills_of(&libp, slug);
    let cart = root.join(slug);
    if all.is_empty() && !cart.join("workspace.toml").is_file() && !cart.join("cartridge.toml").is_file() {
        return Err(Error::Other(format!("no cartridge `{slug}` and no skills of it in {lib}")));
    }
    let ct = toml_at(&cart.join("cartridge.toml"));
    let ws = toml_at(&cart.join("workspace.toml"));
    let first = |a: String, b: String| if a.is_empty() { b } else { a };
    let pin = Pin {
        name: first(first(s_at(&ct, "cartridge", "name"), s_at(&ws, "workspace", "name")), slug.to_string()),
        version: first(s_at(&ct, "cartridge", "version"), s_at(&ws, "cartridge", "version")),
        source_type: s_at(&ws, "cartridge", "source_type"),
        source_url: s_at(&ws, "cartridge", "source_url"),
        commit: s_at(&ws, "cartridge", "commit"),
    };
    let description = first(s_at(&ct, "cartridge", "description"), s_at(&ws, "workspace", "description"));
    let entrypoints: Vec<(String, String, String)> = ct
        .get("entrypoints")
        .and_then(|x| x.as_array())
        .map(|a| a.iter().map(|e| (e.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(), e.get("command").and_then(|x| x.as_str()).unwrap_or("").to_string(), e.get("description").and_then(|x| x.as_str()).unwrap_or("").to_string())).filter(|(_, c, _)| !c.is_empty()).collect())
        .unwrap_or_default();
    // Box recipe + run config: needs.
    let sb = ws.get("sandbox");
    let rc = super::super::runconfig::load_or_default(root, slug);
    let mut secrets: BTreeSet<String> = BTreeSet::new();
    secrets.extend(list_at(sb.and_then(|s| s.get("secrets"))));
    secrets.extend(list_at(sb.and_then(|s| s.get("keys"))));
    secrets.extend(rc.mine_secrets.iter().cloned());
    secrets.extend(rc.mine_keys.iter().cloned());
    let (proven, rest): (Vec<PkgSkill>, Vec<PkgSkill>) = all.into_iter().partition(|k| k.status == "pass");
    let mut claimed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut proved_without = vec![];
    for k in &proven {
        if k.needs.is_empty() {
            continue;
        }
        for c in classes_of(&k.needs) {
            claimed.entry(c.to_string()).or_default().push(k.name.clone());
        }
        if k.needs_check.starts_with("proved") {
            proved_without.push(k.name.clone());
        }
    }
    let needs = Needs {
        image: sb.and_then(|s| s.get("image")).and_then(|x| x.as_str()).unwrap_or("").to_string(),
        cpus: sb.and_then(|s| s.get("cpus")).and_then(|x| x.as_float().or(x.as_integer().map(|i| i as f64))),
        memory_mb: sb.and_then(|s| s.get("memory_mb")).and_then(|x| x.as_integer()),
        network: sb.and_then(|s| s.get("network")).and_then(|x| x.as_str()).unwrap_or("").to_string(),
        gpu_lane: sb.and_then(|s| s.get("gpu")).is_some(),
        net_allow: rc.net_allow.clone(),
        secrets: secrets.into_iter().collect(),
        claimed,
        proved_without,
        unreachable: rc.unreachable.clone(),
    };
    let recipe_setup = sb.and_then(|s| s.get("setup")).and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let recipe_env: Vec<String> = sb.and_then(|s| s.get("env")).and_then(|x| x.as_table()).map(|t| t.keys().cloned().collect()).unwrap_or_default();
    let coverage = coverage_of(&libp, slug);
    let manifest = Manifest {
        format: FORMAT.into(),
        slug: slug.into(),
        lib: super::lib_label(lib),
        generated_ms: now_ms,
        cartridge: pin,
        skills: proven,
        not_packaged: rest,
        needs,
        coverage,
        files: BTreeMap::new(),
        skipped_links: vec![],
    };
    let mut b = Built { manifest, purpose: String::new(), usage: String::new(), recipe_setup, recipe_env, entrypoints };
    b.purpose = purpose_md(&b, &description);
    b.usage = usage_md(&b);
    Ok(b)
}

/// Proven skills best first: dry before wet, then index rank, then name.
fn by_rank(v: &[PkgSkill]) -> Vec<&PkgSkill> {
    let mut o: Vec<&PkgSkill> = v.iter().collect();
    o.sort_by(|a, b| (a.kind != "dry").cmp(&(b.kind != "dry")).then(b.rank.cmp(&a.rank)).then(a.name.cmp(&b.name)));
    o
}

fn names(v: &[String]) -> String {
    v.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")
}

/// Sentences of the proven skills' descriptions that say what not to use them for.
fn not_for_lines(proven: &[PkgSkill]) -> Vec<String> {
    const CUES: &[&str] = &["not for ", "do not use", "don't use", "never use", "not meant for", "not suitable"];
    let mut seen = BTreeSet::new();
    let mut o = vec![];
    for k in by_rank(proven) {
        for s in k.description.split(". ") {
            let l = s.to_lowercase();
            if CUES.iter().any(|c| l.contains(c)) {
                let t = clip(s.trim().trim_end_matches('.'), CLIP);
                if seen.insert(t.to_lowercase()) {
                    o.push(format!("{t} (`{}`)", k.name));
                }
            }
        }
    }
    o.truncate(MAX_NOT_FOR);
    o
}

fn purpose_md(b: &Built, description: &str) -> String {
    let m = &b.manifest;
    let p = &m.cartridge;
    let proven = &m.skills;
    let (wet, dry) = (proven.iter().filter(|k| k.kind == "wet").count(), proven.iter().filter(|k| k.kind == "dry").count());
    let mut o = format!("# {}\n\n", p.name);
    if !description.is_empty() {
        o += &format!("{description}\n\n");
    }
    // What it is
    o += "## What it is\n\n";
    let mut src = vec![];
    if !p.version.is_empty() {
        src.push(format!("version {}", p.version));
    }
    if !p.source_url.is_empty() {
        src.push(format!("source {}{}", p.source_url, if p.commit.is_empty() { String::new() } else { format!(" at commit {}", p.commit) }));
    }
    o += &format!("- Cartridge `{}`{}.\n", m.slug, if src.is_empty() { String::new() } else { format!(", {}", src.join(", ")) });
    o += &format!("- {} proven skill(s) in this package ({dry} dry: how to use the program; {wet} wet: how it works inside). Each was run by SkillBridge's own verify and passed.\n", proven.len());
    if !b.entrypoints.is_empty() {
        let mut eps: Vec<String> = b.entrypoints.iter().take(MAX_ENTRYPOINTS).map(|(_, c, d)| if d.is_empty() || d == c { format!("`{c}`") } else { format!("`{c}` ({})", clip(d, 100)) }).collect();
        if b.entrypoints.len() > MAX_ENTRYPOINTS {
            eps.push(format!("+{} more", b.entrypoints.len() - MAX_ENTRYPOINTS));
        }
        o += &format!("- Entry points: {}.\n", eps.join(", "));
    }
    // When to use
    o += "\n## When to use it\n\n";
    let uw: Vec<&PkgSkill> = by_rank(proven).into_iter().filter(|k| !k.use_when.is_empty()).collect();
    if uw.is_empty() {
        o += "- No proven skill yet: nothing here is ready to rely on.\n";
    }
    let mut seen = BTreeSet::new();
    let mut n = 0;
    for k in &uw {
        let t = clip(&k.use_when, CLIP);
        if !seen.insert(t.to_lowercase()) {
            continue;
        }
        if n == MAX_USE_WHEN {
            break;
        }
        o += &format!("- {t} (`{}`)\n", k.name);
        n += 1;
    }
    if uw.len() > n {
        o += &format!("- … and the asks of {} more proven skill(s): see USAGE.md.\n", uw.len() - n);
    }
    // When not to use
    o += "\n## When NOT to use it\n\n";
    o += "- For a task none of the proven skills covers: an unproven skill (see Limits) is a lead, not a recipe.\n";
    for l in not_for_lines(proven) {
        o += &format!("- {l}\n");
    }
    if !m.needs.unreachable.is_empty() {
        o += &format!("- When the job needs what the box here can never provide: {}.\n", m.needs.unreachable.iter().map(|w| format!("\"{}\"", w.trim())).collect::<Vec<_>>().join(", "));
    }
    let blocked: Vec<String> = m.not_packaged.iter().filter(|k| k.status == "needs").map(|k| k.name.clone()).collect();
    if !blocked.is_empty() {
        o += &format!("- When you can't meet a skill's stated needs: {} skill(s) stopped at their needs (Limits).\n", blocked.len());
    }
    // What it needs
    o += "\n## What it needs\n\n";
    let nd = &m.needs;
    let mut box_line = vec![];
    if !nd.image.is_empty() {
        box_line.push(format!("image `{}`", nd.image));
    }
    if let Some(c) = nd.cpus {
        box_line.push(format!("{c} CPU"));
    }
    if let Some(mb) = nd.memory_mb {
        box_line.push(format!("{mb} MB RAM"));
    }
    if !box_line.is_empty() {
        o += &format!("- Box: {}.\n", box_line.join(", "));
    } else {
        o += "- Box: no box recipe in the cartridge (the engine's default box).\n";
    }
    o += &format!("- GPU: {}.\n", if nd.gpu_lane { "the recipe declares a GPU lane ([sandbox.gpu])" } else { "none in the recipe (proofs ran on CPU)" });
    let net = match (nd.network.as_str(), nd.net_allow.is_empty()) {
        ("", true) => "none declared".to_string(),
        (n, true) => format!("`{n}`"),
        ("", false) => format!("to {}", nd.net_allow.join(", ")),
        (n, false) => format!("`{n}`, to {}", nd.net_allow.join(", ")),
    };
    o += &format!("- Network: {net}.\n");
    o += &format!("- Secrets / keys (names only): {}.\n", if nd.secrets.is_empty() { "none".to_string() } else { names(&nd.secrets) });
    for (c, who) in &nd.claimed {
        let without: Vec<&String> = who.iter().filter(|w| nd.proved_without.contains(w)).collect();
        o += &format!(
            "- Claimed `{c}` by {} proven skill(s): {}{}.\n",
            who.len(),
            names(who),
            if without.is_empty() { String::new() } else { format!("; {} of them passed SkillBridge's verify in the box above despite the claim", without.len()) }
        );
    }
    let heavy: Vec<String> = proven.iter().filter(|k| k.labels.iter().any(|l| l == "heavy")).map(|k| k.name.clone()).collect();
    if !heavy.is_empty() {
        o += &format!("- Time: {} proven skill(s) took a long verify run on this box (index label `heavy`): {}.\n", heavy.len(), names(&heavy));
    }
    // Limits
    o += "\n## Limits\n\n";
    if let Some(c) = &m.coverage {
        o += &format!("- Coverage: {:.1}% of {} surface items covered by a wet and a dry skill, {:.1}% proven both ways; {} gap(s) (reports/{}.coverage.md).\n", c.score, c.total, c.proven_score, c.gaps, m.slug);
    } else {
        o += "- Coverage: no coverage report for this cartridge in this library yet.\n";
    }
    let mut groups: BTreeMap<String, Vec<&PkgSkill>> = BTreeMap::new();
    for k in &m.not_packaged {
        groups.entry(k.status.clone()).or_default().push(k);
    }
    if groups.is_empty() {
        o += "- Not proven: none in this library (every skill of this cartridge here passed).\n";
    }
    for (st, ks) in &groups {
        let what = match st.as_str() {
            "fail" => "failed SkillBridge's verify",
            "needs" => "need gear or access the box did not have",
            "quarantined" => "quarantined by the safety check",
            "shipped" => "shipped with the program, not run by SkillBridge",
            "reference" => "reference only, nothing to run",
            _ => "not proven",
        };
        o += &format!("- {st} ({}, {what}):", ks.len());
        if ks.len() <= MAX_REASONS {
            o += "\n";
            for k in ks {
                o += &format!("  - `{}`{}\n", k.name, if k.note.is_empty() { String::new() } else { format!(": {}", clip(&k.note, 160)) });
            }
        } else {
            o += &format!(" {} (reasons in manifest.json)\n", ks.iter().map(|k| format!("`{}`", k.name)).collect::<Vec<_>>().join(", "));
        }
    }
    // Unproven claims inside proven skills.
    let unex: Vec<(String, String)> = proven.iter().filter_map(|k| k.labels.iter().find_map(|l| l.strip_prefix("claims-unexercised:")).map(|f| (k.name.clone(), f.trim().to_string()))).collect();
    if !unex.is_empty() {
        o += &format!("- Options a proven skill's steps mention but its verify never ran ({} skill(s); treat them as unproven):", unex.len());
        if unex.len() <= MAX_REASONS {
            o += "\n";
            for (n, f) in &unex {
                o += &format!("  - `{n}`: {}\n", clip(f, 160));
            }
        } else {
            o += &format!(" {} (flags in manifest.json labels)\n", unex.iter().map(|(n, _)| format!("`{n}`")).collect::<Vec<_>>().join(", "));
        }
    }
    let unchecked: Vec<&PkgSkill> = proven.iter().filter(|k| !k.needs.is_empty() && !k.needs_check.starts_with("proved")).collect();
    if !unchecked.is_empty() {
        o += &format!("- Needs claims a verify run did not settle ({}):\n", unchecked.len());
        for k in unchecked.iter().take(MAX_REASONS) {
            o += &format!("  - `{}`: {}\n", k.name, clip(&k.needs, 160));
        }
        if unchecked.len() > MAX_REASONS {
            o += &format!("  - +{} more (manifest.json)\n", unchecked.len() - MAX_REASONS);
        }
    }
    o += "\nGenerated by SkillBridge from the library (no model). USAGE.md says how; manifest.json lists every skill and file.\n";
    o
}

fn usage_md(b: &Built) -> String {
    let m = &b.manifest;
    let proven = &m.skills;
    let pass: BTreeSet<&str> = proven.iter().map(|k| k.name.as_str()).collect();
    let mut o = format!("# Using {}\n\n", m.cartridge.name);
    // Install
    o += "## Install\n\n";
    if !m.cartridge.source_url.is_empty() {
        o += &format!("- Source: {}{}.\n", m.cartridge.source_url, if m.cartridge.commit.is_empty() { String::new() } else { format!(" at commit {}", m.cartridge.commit) });
    }
    if !m.needs.image.is_empty() || !b.recipe_setup.is_empty() {
        o += &format!("- Box recipe: image `{}`{}.\n", if m.needs.image.is_empty() { "(default)" } else { m.needs.image.as_str() }, if m.needs.network.is_empty() { String::new() } else { format!(", network `{}`", m.needs.network) });
        if !b.recipe_setup.is_empty() {
            o += "- Setup (run once in the program's folder):\n\n```bash\n";
            o += &b.recipe_setup;
            o += "\n```\n";
        }
        if !b.recipe_env.is_empty() {
            o += &format!("- Environment the recipe sets: {}.\n", names(&b.recipe_env));
        }
    } else {
        o += "- No box recipe in the cartridge.\n";
    }
    if !b.entrypoints.is_empty() {
        o += "- Entry points:\n";
        for (n, c, _) in b.entrypoints.iter().take(MAX_ENTRYPOINTS) {
            o += &format!("  - {n}: `{c}`\n");
        }
        if b.entrypoints.len() > MAX_ENTRYPOINTS {
            o += &format!("  - +{} more (cartridge.toml)\n", b.entrypoints.len() - MAX_ENTRYPOINTS);
        }
    }
    // Run
    o += "\n## Run (proven, no model)\n\n";
    let runs: Vec<&PkgSkill> = by_rank(proven).into_iter().filter(|k| !k.run.is_empty()).collect();
    if runs.is_empty() {
        o += "No proven skill has a run command yet.\n";
    } else {
        o += "From the skill's folder (`cd skills/<skill>`):\n\n| skill | kind | run |\n|---|---|---|\n";
        for k in &runs {
            o += &format!("| `{}` | {} | `{}` |\n", k.name, k.kind, k.run.replace('|', "\\|"));
        }
    }
    // Intent map
    o += "\n## Asks → skills (proven only)\n\n";
    let with: Vec<&PkgSkill> = by_rank(proven).into_iter().filter(|k| !k.intents.is_empty()).collect();
    if with.is_empty() {
        o += "No proven skill lists asks (`## Prompts`) yet.\n";
    }
    for k in &with {
        let (pw, uw): (Vec<String>, Vec<String>) = k.wet.iter().cloned().partition(|w| pass.contains(w.as_str()));
        o += &format!("### `{}` ({})", k.name, k.kind);
        if !pw.is_empty() {
            o += &format!(" → wet: {}", names(&pw));
        }
        if !uw.is_empty() {
            o += &format!(" (+{} unproven wet not packaged)", uw.len());
        }
        o += "\n\n";
        for i in &k.intents {
            o += &format!("- {}\n", i.replace('\n', " "));
        }
        o += "\n";
    }
    // Examples
    o += "## Examples\n\n";
    let ex: Vec<&PkgSkill> = by_rank(proven).into_iter().filter(|k| !k.intents.is_empty() && !k.run.is_empty()).take(MAX_EXAMPLES).collect();
    if ex.is_empty() {
        o += "None yet (no proven skill has both an ask and a run command).\n";
    }
    for k in ex {
        o += &format!("- Ask \"{}\" → `skills/{}`: `{}`\n", k.intents[0].replace('\n', " "), k.name, k.run);
    }
    // Status
    let mut st: BTreeMap<&str, usize> = BTreeMap::new();
    for k in &m.not_packaged {
        *st.entry(k.status.as_str()).or_default() += 1;
    }
    o += &format!(
        "\n## Status\n\n- Packaged (pass): {} ({} dry, {} wet).\n- Not packaged: {}.\n",
        proven.len(),
        proven.iter().filter(|k| k.kind == "dry").count(),
        proven.iter().filter(|k| k.kind == "wet").count(),
        if st.is_empty() { "none".to_string() } else { st.iter().map(|(s, n)| format!("{n} {s}")).collect::<Vec<_>>().join(", ") }
    );
    o
}

/// Copy `from` into `to` byte for byte (regular files and folders; symlinks
/// are skipped and returned). Permissions ride with `fs::copy`.
fn copy_skill(from: &Path, to: &Path, rel: &str, skipped: &mut Vec<String>) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    let mut es: Vec<_> = std::fs::read_dir(from)?.flatten().collect();
    es.sort_by_key(|e| e.file_name());
    for e in es {
        let ft = e.file_type()?;
        let n = e.file_name().to_string_lossy().to_string();
        let r = format!("{rel}/{n}");
        if ft.is_symlink() {
            skipped.push(r);
        } else if ft.is_dir() {
            copy_skill(&e.path(), &to.join(&n), &r, skipped)?;
        } else if ft.is_file() {
            std::fs::copy(e.path(), to.join(&n))?;
        }
    }
    Ok(())
}

/// Every file under `d` as (`/`-relative path, sha256), sorted; and total bytes.
fn hash_tree(d: &Path, rel: &str, out: &mut BTreeMap<String, String>, bytes: &mut u64) -> std::io::Result<()> {
    let mut es: Vec<_> = std::fs::read_dir(d)?.flatten().collect();
    es.sort_by_key(|e| e.file_name());
    for e in es {
        let ft = e.file_type()?;
        let n = e.file_name().to_string_lossy().to_string();
        let r = if rel.is_empty() { n.clone() } else { format!("{rel}/{n}") };
        if ft.is_dir() {
            hash_tree(&e.path(), &r, out, bytes)?;
        } else if ft.is_file() {
            let data = std::fs::read(e.path())?;
            *bytes += data.len() as u64;
            out.insert(r, super::super::probe::sha256_hex(&data));
        }
    }
    Ok(())
}

/// Write the package into the stage folder and return its summary.
fn fill_stage(b: &mut Built, stage: &Path, pk: &Path, slug: &str, lib: &str) -> Result<Summary> {
    std::fs::create_dir_all(stage.join(SKILLS))?;
    std::fs::write(stage.join(PURPOSE_FILE), &b.purpose)?;
    std::fs::write(stage.join(USAGE_FILE), &b.usage)?;
    let mut skipped = vec![];
    for k in &b.manifest.skills {
        copy_skill(&k.dir, &stage.join(SKILLS).join(&k.name), &format!("skills/{}", k.name), &mut skipped)?;
    }
    let mut files = BTreeMap::new();
    let mut bytes = 0;
    hash_tree(stage, "", &mut files, &mut bytes)?;
    b.manifest.files = files;
    b.manifest.skipped_links = skipped;
    let mj = serde_json::to_string_pretty(&b.manifest).map_err(|e| Error::Other(e.to_string()))? + "\n";
    std::fs::write(stage.join(MANIFEST_FILE), &mj)?;
    Ok(Summary {
        slug: slug.into(),
        lib: super::lib_label(lib),
        dir: pk.join(slug).display().to_string(),
        skills: b.manifest.skills.len(),
        not_packaged: b.manifest.not_packaged.len(),
        files: b.manifest.files.len() + 1,
        bytes: bytes + mj.len() as u64,
        manifest_sha256: super::super::probe::sha256_hex(mj.as_bytes()),
    })
}

/// Write `<lib>/packages/<slug>/` (staged, then swapped in whole). `lib`
/// None is the real library. Only that folder is written.
pub fn write(root: &Path, slug: &str, lib: Option<&str>, now_ms: u64) -> Result<Summary> {
    let lib = lib_name(lib)?;
    let mut b = build(root, &lib, slug, now_ms)?;
    let pk = root.join(&lib).join(PACKAGES);
    std::fs::create_dir_all(&pk)?;
    let stage = pk.join(format!(".{slug}.tmp-{now_ms}"));
    let _ = std::fs::remove_dir_all(&stage);
    let res = fill_stage(&mut b, &stage, &pk, slug, &lib);
    let s = match res {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(e);
        }
    };
    let fin = pk.join(slug);
    let old = pk.join(format!(".{slug}.old-{now_ms}"));
    if fin.exists() {
        std::fs::rename(&fin, &old)?;
    }
    if let Err(e) = std::fs::rename(&stage, &fin) {
        if old.exists() {
            let _ = std::fs::rename(&old, &fin);
        }
        let _ = std::fs::remove_dir_all(&stage);
        return Err(e.into());
    }
    let _ = std::fs::remove_dir_all(&old);
    Ok(s)
}

/// The post-batch step: write the package when the cartridge's run config
/// sets `package_after_batch = true` (default false). Returns the log line.
pub fn after_batch(root: &Path, slug: &str, lib: &str) -> Option<String> {
    if !super::super::runconfig::load_or_default(root, slug).package_after_batch {
        return None;
    }
    Some(match write(root, slug, Some(lib), crate::cartridge::now_ms()) {
        Ok(s) => format!("{slug}: package written to {lib}/{PACKAGES}/{slug} ({} proven skill(s), {} file(s))", s.skills, s.files),
        Err(e) => format!("{slug}: package not written: {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dos-pkg-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn skill(lib: &Path, name: &str, slug: &str, kind: &str, status: &str, extra: &str, body: &str) {
        let d = lib.join(SKILLS).join(name);
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::create_dir_all(d.join("assets")).unwrap();
        let proof = if status == "pass" { "  skillbridge-proof: \"scripts/verify.sh ran: exit 0\"\n  skillbridge-run: \"scripts/run.sh <file>\"\n" } else { "" };
        std::fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: \"Does {name}. Use when the user wants {name}. Not for {name}-xl jobs.\"\nmetadata:\n  skillbridge-cartridge: \"{slug}\"\n  skillbridge-kind: \"{kind}\"\n  skillbridge-verified: \"{status}\"\n{proof}{extra}---\n\n# {name}\n\n{body}\n## Steps\n1. run it\n"),
        )
        .unwrap();
        std::fs::write(d.join("scripts").join("run.sh"), format!("#!/bin/sh\necho {name}\n")).unwrap();
        std::fs::write(d.join("assets").join("verify.log"), "ok\n").unwrap();
    }

    /// A workspaces root with a cartridge `toy` (recipe + run config) and a library.
    fn fixture(tag: &str) -> PathBuf {
        let root = tmp(tag);
        let c = root.join("toy");
        std::fs::create_dir_all(&c).unwrap();
        std::fs::write(c.join("cartridge.toml"), "[cartridge]\nname = \"Toy\"\nversion = \"1.2.3\"\ndescription = \"A toy program.\"\n\n[[entrypoints]]\nname = \"toy\"\ncommand = \"toy\"\ndescription = \"the CLI\"\n").unwrap();
        std::fs::write(c.join("workspace.toml"), "[workspace]\nname = \"Toy\"\nslug = \"toy\"\n\n[cartridge]\nsource_type = \"github\"\nsource_url = \"github.com/x/toy\"\ncommit = \"abc1234\"\n\n[sandbox]\nimage = \"img:1\"\ncpus = 2.0\nmemory_mb = 4096\nnetwork = \"open\"\nsecrets = [\"TOY_TOKEN\"]\nsetup = \"pip install toy\"\n\n[sandbox.env]\nHOME = \"/h\"\n").unwrap();
        std::fs::create_dir_all(root.join(".dos").join("run-config")).unwrap();
        std::fs::write(root.join(".dos/run-config/toy.toml"), "unreachable = [\"apple mps\"]\nnet_allow = [\"example.org\"]\n").unwrap();
        let lib = root.join(LIBRARY_DIR);
        skill(&lib, "use-toy", "toy", "dry", "pass", "  skillbridge-wet: \"toy-core,toy-broken\"\n  skillbridge-needs: \"a GPU and network\"\n  skillbridge-needs-check: \"proved: the verify run passed despite the claim\"\n", "## Prompts\n- Toy <file>\n- Toy <file> fast\n");
        skill(&lib, "toy-core", "toy", "wet", "pass", "", "");
        skill(&lib, "toy-broken", "toy", "wet", "fail", "  skillbridge-fail: \"verify.sh exit 1\"\n", "");
        skill(&lib, "toy-gpu", "toy", "dry", "needs", "  skillbridge-needs: \"a GPU\"\n", "## Prompts\n- Toy on a GPU\n");
        skill(&lib, "other-thing", "other", "dry", "pass", "", "## Prompts\n- Other\n");
        std::fs::write(lib.join("index.json"), r#"{"generated_ms":1,"lib":".skill-library","skills":{"use-toy":{"slug":"toy","kind":"dry","status":"pass","category":"toy/toy","rank":80,"labels":["claims-unexercised: --fast --slow","heavy"]}},"categories":{}}"#).unwrap();
        root
    }

    fn tree_hash(d: &Path) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        let mut n = 0;
        hash_tree(d, "", &mut m, &mut n).unwrap();
        m
    }

    #[test]
    fn a_package_holds_purpose_usage_manifest_and_only_the_proven_skills_unchanged() {
        let root = fixture("shape");
        let lib = root.join(LIBRARY_DIR);
        let skills_before = tree_hash(&lib.join(SKILLS));
        let proof_before: Vec<String> = ["use-toy", "toy-core", "toy-broken"].iter().map(|n| super::super::skill_proof_hash(&lib.join(SKILLS).join(n))).collect();
        let s = write(&root, "toy", None, 1000).unwrap();
        assert_eq!((s.skills, s.not_packaged), (2, 2));
        let p = lib.join(PACKAGES).join("toy");
        // only proven skills, byte for byte
        let copied: Vec<String> = std::fs::read_dir(p.join(SKILLS)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect::<BTreeSet<_>>().into_iter().collect();
        assert_eq!(copied, vec!["toy-core".to_string(), "use-toy".to_string()]);
        for n in &copied {
            assert_eq!(tree_hash(&p.join(SKILLS).join(n)), tree_hash(&lib.join(SKILLS).join(n)), "{n} copied unchanged");
        }
        // the library's skills (SKILL.md, scripts, proofs) are untouched, proof hashes too
        assert_eq!(tree_hash(&lib.join(SKILLS)), skills_before);
        let proof_after: Vec<String> = ["use-toy", "toy-core", "toy-broken"].iter().map(|n| super::super::skill_proof_hash(&lib.join(SKILLS).join(n))).collect();
        assert_eq!(proof_before, proof_after);
        // manifest: files and their sha256
        let mj: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p.join(MANIFEST_FILE)).unwrap()).unwrap();
        assert_eq!(mj["format"], FORMAT);
        assert_eq!(mj["slug"], "toy");
        assert_eq!(mj["cartridge"]["version"], "1.2.3");
        assert_eq!(mj["cartridge"]["commit"], "abc1234");
        assert_eq!(mj["generated_ms"], 1000);
        let files = mj["files"].as_object().unwrap();
        assert_eq!(*files, {
            let mut m = serde_json::Map::new();
            for (k, v) in tree_hash(&p) {
                if k != MANIFEST_FILE {
                    m.insert(k, serde_json::Value::String(v));
                }
            }
            m
        });
        assert!(files.contains_key("PURPOSE.md") && files.contains_key("USAGE.md") && files.contains_key("skills/use-toy/SKILL.md"));
        // independently of hash_tree: the sha256 of the bytes on disk
        for f in ["PURPOSE.md", "USAGE.md", "skills/use-toy/SKILL.md", "skills/toy-core/scripts/run.sh"] {
            assert_eq!(files[f], super::super::super::probe::sha256_hex(&std::fs::read(p.join(f)).unwrap()), "{f}");
        }
        let sk = mj["skills"].as_array().unwrap();
        assert_eq!(sk.iter().map(|k| k["name"].as_str().unwrap()).collect::<Vec<_>>(), vec!["toy-core", "use-toy"]);
        assert_eq!(sk[1]["intents"], serde_json::json!(["Toy <file>", "Toy <file> fast"]));
        assert_eq!(sk[1]["status"], "pass");
        assert_eq!(sk[1]["needs"], "a GPU and network");
        assert_eq!(sk[1]["labels"], serde_json::json!(["claims-unexercised: --fast --slow", "heavy"]));
        assert_eq!(mj["needs"]["secrets"], serde_json::json!(["TOY_TOKEN"]));
        assert_eq!(mj["needs"]["claimed"]["gpu"], serde_json::json!(["use-toy"]));
        assert_eq!(mj["needs"]["proved_without"], serde_json::json!(["use-toy"]));
        assert!(mj["not_packaged"].as_array().unwrap().iter().all(|k| k["status"] != "pass"));
        // other cartridges stay out
        assert!(!std::fs::read_to_string(p.join(MANIFEST_FILE)).unwrap().contains("other-thing"));
        // PURPOSE / USAGE say what the brief asks
        let pu = std::fs::read_to_string(p.join(PURPOSE_FILE)).unwrap();
        for want in ["# Toy", "A toy program.", "## When to use it", "Use when the user wants use-toy", "## When NOT to use it", "Not for use-toy-xl jobs", "\"apple mps\"", "## What it needs", "`TOY_TOKEN`", "example.org", "Claimed `gpu`", "## Limits", "`toy-broken`: verify.sh exit 1", "`toy-gpu`: a GPU", "commit abc1234", "`use-toy`: --fast --slow", "Time: 1 proven skill(s)", "passed SkillBridge's verify in the box above despite the claim"] {
            assert!(pu.contains(want), "PURPOSE.md lacks {want:?}:\n{pu}");
        }
        let us = std::fs::read_to_string(p.join(USAGE_FILE)).unwrap();
        for want in ["pip install toy", "`HOME`", "| `use-toy` | dry | `scripts/run.sh <file>` |", "### `use-toy` (dry) → wet: `toy-core` (+1 unproven wet not packaged)", "- Toy <file> fast", "Ask \"Toy <file>\" → `skills/use-toy`"] {
            assert!(us.contains(want), "USAGE.md lacks {want:?}:\n{us}");
        }
        // an unproven skill's asks are not in the map
        assert!(!us.contains("Toy on a GPU"));
        assert!(!us.contains("other-thing"));
        let _ = std::fs::remove_dir_all(&root);
    }


    #[test]
    fn a_skills_intents_md_is_packaged_listed_in_the_manifest_and_read_for_its_asks() {
        let root = fixture("sidecar");
        let lib = root.join(LIBRARY_DIR);
        let side = lib.join(SKILLS).join("toy-core").join(super::super::super::skillindex::INTENTS_FILE);
        std::fs::write(&side, "## Prompts\n\n- Run the toy core on <file>\n").unwrap();
        write(&root, "toy", None, 1000).unwrap();
        let p = lib.join(PACKAGES).join("toy");
        let mj: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p.join(MANIFEST_FILE)).unwrap()).unwrap();
        let f = "skills/toy-core/intents.md";
        assert_eq!(mj["files"][f], super::super::super::probe::sha256_hex(&std::fs::read(&side).unwrap()), "intents.md is in the manifest");
        assert_eq!(std::fs::read(p.join(f)).unwrap(), std::fs::read(&side).unwrap());
        let k = mj["skills"].as_array().unwrap().iter().find(|k| k["name"] == "toy-core").unwrap().clone();
        assert_eq!(k["intents"], serde_json::json!(["Run the toy core on <file>"]));
        assert!(std::fs::read_to_string(p.join(USAGE_FILE)).unwrap().contains("Run the toy core on <file>"));
        assert!(k.get("asks_stale").is_none(), "no proof recorded an intents sha");
        // a proof recorded the sha, then the asks changed: flagged in the manifest, still packaged
        let core = lib.join(SKILLS).join("toy-core");
        std::fs::create_dir_all(core.join("assets")).unwrap();
        std::fs::write(core.join("assets").join(super::super::PROOF_FILE), super::super::proof_key(&core, "p")).unwrap();
        super::super::record_proof_intents(&core);
        std::fs::write(&side, "## Prompts

- Run the toy core on <file> twice
").unwrap();
        write(&root, "toy", None, 1001).unwrap();
        let mj: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p.join(MANIFEST_FILE)).unwrap()).unwrap();
        let k = mj["skills"].as_array().unwrap().iter().find(|k| k["name"] == "toy-core").unwrap().clone();
        assert_eq!((k["asks_stale"].clone(), k["status"].clone()), (serde_json::json!(true), serde_json::json!("pass")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn packaging_is_deterministic_replaces_the_old_package_and_survives_the_library_read() {
        let root = fixture("det");
        let lib = root.join(LIBRARY_DIR);
        let a = write(&root, "toy", None, 1000).unwrap();
        let p = lib.join(PACKAGES).join("toy");
        let h1 = tree_hash(&p);
        std::fs::write(p.join("stray.txt"), "x").unwrap();
        let b = write(&root, "toy", None, 2000).unwrap();
        let h2 = tree_hash(&p);
        assert!(!h2.contains_key("stray.txt"), "a new package replaces the old folder whole");
        for (k, v) in &h1 {
            if k != MANIFEST_FILE {
                assert_eq!(h2.get(k), Some(v), "{k} is the same for the same library");
            }
        }
        assert_ne!(a.manifest_sha256, b.manifest_sha256, "only generated_ms moves");
        // no stage / old folders left
        let left: Vec<String> = std::fs::read_dir(lib.join(PACKAGES)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        assert_eq!(left, vec!["toy".to_string()]);
        // the library listing (which migrates old per-cartridge folders) keeps packages/
        let n = super::super::with_lib(LIBRARY_DIR, || super::super::library(&root).len());
        assert_eq!(n, 5);
        assert_eq!(tree_hash(&p), h2, "packages/ survives library()");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn packaging_validates_the_library_and_slug_and_writes_shadows_only_there() {
        let root = fixture("lib");
        assert!(write(&root, "toy", Some(".skill-library-../x"), 1).is_err());
        assert!(write(&root, "toy", Some("elsewhere"), 1).is_err());
        assert!(write(&root, "../toy", None, 1).is_err());
        assert!(write(&root, "nope", None, 1).is_err(), "no cartridge, no skills");
        assert!(write(&root, "toy", Some(".skill-library-sh"), 1).is_err(), "no such shadow library");
        // a shadow library: written there, the real library untouched
        let sh = root.join(".skill-library-sh");
        skill(&sh, "use-toy", "toy", "dry", "pass", "", "## Prompts\n- Toy <file>\n");
        let real_before = tree_hash(&root.join(LIBRARY_DIR));
        let s = write(&root, "toy", Some(".skill-library-sh"), 5).unwrap();
        assert_eq!(s.skills, 1);
        assert!(sh.join(PACKAGES).join("toy").join(MANIFEST_FILE).is_file());
        assert_eq!(tree_hash(&root.join(LIBRARY_DIR)), real_before);
        assert!(!root.join(LIBRARY_DIR).join(PACKAGES).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_post_batch_package_is_off_unless_the_run_config_turns_it_on() {
        let root = fixture("after");
        assert_eq!(after_batch(&root, "toy", LIBRARY_DIR), None);
        assert!(!root.join(LIBRARY_DIR).join(PACKAGES).exists(), "default: nothing written");
        let rc = root.join(".dos/run-config/toy.toml");
        let t = std::fs::read_to_string(&rc).unwrap();
        std::fs::write(&rc, format!("{t}package_after_batch = true\n")).unwrap();
        let line = after_batch(&root, "toy", LIBRARY_DIR).unwrap();
        assert!(line.contains("package written") && line.contains("2 proven skill(s)"), "{line}");
        assert!(root.join(LIBRARY_DIR).join(PACKAGES).join("toy").join(PURPOSE_FILE).is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
    /// Offline tool (ignored): writes the packages of SB_PKG_SLUGS (comma
    /// list) in SB_PKG_LIB (default the real-named one) under SB_PKG_ROOT, a
    /// COPY of a workspaces root (never the live one).
    #[test]
    #[ignore]
    fn offline_package() {
        let root = PathBuf::from(std::env::var("SB_PKG_ROOT").expect("SB_PKG_ROOT"));
        assert!(!root.starts_with("/var/lib/skillbridge"), "offline copies only");
        let lib = std::env::var("SB_PKG_LIB").ok();
        for slug in std::env::var("SB_PKG_SLUGS").expect("SB_PKG_SLUGS").split(',') {
            let s = write(&root, slug.trim(), lib.as_deref(), crate::cartridge::now_ms()).unwrap();
            println!("PKG {}", serde_json::to_string(&s).unwrap());
        }
    }
}
