//! Miner v2 skill compiler: turns one CLI command vein (`rea scan`) into a
//! wet skill with no model. It reads the command's own help, runs it on a
//! small fixture in the box, and writes SKILL.md, scripts/run.sh,
//! scripts/verify.sh and assets/. SkillBridge then proves it like any other
//! skill; the compiler never sets a status.
//!
//! Fixtures: the box's own /bin/true (as fixture.elf) is the default. A
//! cartridge can also have a fixture bank outside every skill library
//! (`compile-fixtures/<slug>/` beside the workspaces root, with a
//! manifest.json), and the compiler picks the bank file whose keywords the
//! positional argument's own help text names (an APK, a PE, a pcap...).
//! The chosen file is staged into /out/.compile-fx for the run, and each
//! compiled skill keeps its own copy in assets/ so it stays self-contained.
//!
//! The verify standard (every compiled verify.sh): runs run.sh on the
//! fixture, exit 0, the output parses as JSON, the required top-level keys
//! have their types, and at least one value is tied to the input (the
//! fixture's name, sha256 or size). No `|| true`, no echo-only checks.
//! When the command or its output can't meet that, the vein goes to P2.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use super::SandboxManager;

/// Default fixture file names inside a compiled skill's assets/.
pub const FX_FILE: &str = "fixture.elf";
pub const FX_FILE2: &str = "fixture2.elf";
pub const FX_DIR: &str = "fixture-dir";
/// A destination that must not exist yet (`<outputDirectory>`).
pub const FX_NEW: &str = "new-out";
/// Where bank fixtures are staged for a compile run, under /out (never
/// under /out/skills).
pub const FX_STAGE: &str = ".compile-fx";
/// Overrides where fixture banks live (`$DOS_COMPILE_FIXTURES/<slug>/`).
pub const FIXTURES_ENV: &str = "DOS_COMPILE_FIXTURES";
/// Longest a compiled run may take in the box.
const RUN_SECS: u64 = 90;
/// Most top-level keys a verify checks.
const MAX_KEYS: usize = 8;

/// One fixture file a positional gets: copied from the box (`/bin/true`)
/// or from the cartridge's fixture bank.
#[derive(Debug, Clone, PartialEq)]
pub struct Fx {
    pub name: String,
    /// Some(path in the box) for a box-made fixture; None for a bank file.
    pub from_box: Option<String>,
    /// The help asks for an absolute path.
    pub abs: bool,
}

impl Fx {
    pub fn elf(nth: usize) -> Fx {
        if nth == 0 {
            Fx { name: FX_FILE.into(), from_box: Some("/bin/true".into()), abs: false }
        } else {
            Fx { name: FX_FILE2.into(), from_box: Some("/bin/false".into()), abs: false }
        }
    }
    pub fn bank(name: &str) -> Fx {
        Fx { name: name.into(), from_box: None, abs: false }
    }
}

/// What one positional argument gets.
#[derive(Debug, Clone, PartialEq)]
pub enum Arg {
    File(Fx),
    /// An existing folder (fixture-dir).
    Dir,
    /// A path that must not exist yet.
    NewDir { abs: bool },
    Word(String),
}

/// One positional placeholder of a usage line, with its help text.
#[derive(Debug, Clone, PartialEq)]
pub struct Pos {
    pub name: String,
    pub optional: bool,
    pub desc: String,
}

/// Every positional placeholder in a command's usage line, in order:
/// required (`<x>`) and optional (`[x]`, but not `[options]`), each with its
/// line from the help's `Arguments:` block. None when the usage line has a
/// literal word after the command (a sub-subcommand) or there is none.
pub fn usage_positionals(help: &str, bin: &str, cmd: &str) -> Option<Vec<Pos>> {
    let line = help.lines().map(str::trim).find(|l| l.to_lowercase().starts_with("usage:"))?;
    let rest = line[6..].trim();
    let mut words = rest.split_whitespace().peekable();
    // Skip the program and the command words.
    let mut want: Vec<&str> = vec![bin];
    want.extend(cmd.split_whitespace());
    for w in &want {
        if words.peek().map(|x| x.trim_start_matches("./").rsplit('/').next().unwrap_or(x)) == Some(*w) {
            words.next();
        }
    }
    let mut out = vec![];
    for w in words {
        if let Some(n) = w.strip_prefix('<').and_then(|x| x.strip_suffix('>')) {
            let n = n.trim_end_matches("...");
            if !n.is_empty() {
                out.push(Pos { name: n.to_lowercase(), optional: false, desc: String::new() });
            }
        } else if let Some(n) = w.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
            let n = n.trim_end_matches("...");
            if !n.is_empty() && !n.starts_with('-') && !n.eq_ignore_ascii_case("options") {
                out.push(Pos { name: n.to_lowercase(), optional: true, desc: String::new() });
            }
        } else if w.starts_with('[') || w.starts_with('-') {
            continue;
        } else {
            // A literal word after the command (a sub-subcommand the vein
            // didn't name): not ours to guess.
            return None;
        }
    }
    let descs = argument_lines(help);
    if descs.len() == out.len() {
        for (p, (_, d)) in out.iter_mut().zip(&descs) {
            p.desc = d.clone();
        }
    } else {
        for p in out.iter_mut() {
            if let Some((_, d)) = descs.iter().find(|(n, _)| n.eq_ignore_ascii_case(&p.name)) {
                p.desc = d.clone();
            }
        }
    }
    Some(out)
}

/// The `Arguments:` block of a help text: (name, description) per line.
pub fn argument_lines(help: &str) -> Vec<(String, String)> {
    let mut v = vec![];
    let mut on = false;
    for l in help.lines() {
        if !on {
            on = l.trim() == "Arguments:";
            continue;
        }
        if l.trim().is_empty() || !l.starts_with(' ') {
            break;
        }
        let t = l.trim();
        let (n, d) = t.split_once(char::is_whitespace).unwrap_or((t, ""));
        v.push((n.to_string(), d.trim().to_string()));
    }
    v
}

/// The required positional names only (`Usage: rea scan <path> [options]`
/// -> ["path"]).
pub fn positionals(help: &str, bin: &str, cmd: &str) -> Option<Vec<String>> {
    usage_positionals(help, bin, cmd).map(|v| v.into_iter().filter(|p| !p.optional).map(|p| p.name).collect())
}

/// An option line split into its flag token and its description (the text
/// after the first run of two or more spaces).
fn split_option(line: &str) -> (&str, &str) {
    let flag = line.split_whitespace().next().unwrap_or("");
    let desc = line.find("  ").map(|i| line[i..].trim()).unwrap_or("");
    (flag, desc)
}

/// Options the help really marks as required: the description says
/// "(required)", or starts with "Required" with no with/for/when/unless/if
/// condition after it. "required for summary delivery" and "required with
/// --target-format raw-binary" are conditions, not requirements.
pub fn required_options(help: &str) -> Vec<String> {
    help.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("--"))
        .filter_map(|l| {
            let (flag, desc) = split_option(l);
            let d = desc.to_lowercase();
            let conditional = |rest: &str| matches!(rest.split_whitespace().next(), Some("with" | "for" | "when" | "unless" | "if"));
            let req = d.contains("(required)") || d.strip_prefix("required").is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric()) && !conditional(rest));
            (req && !flag.is_empty()).then(|| flag.to_string())
        })
        .collect()
}

/// `--detail complete` when the help offers it: whole results instead of a
/// summary that needs an --evidence_output bundle.
pub fn detail_flags(help: &str) -> Vec<String> {
    let offers = help.lines().map(str::trim).any(|l| l.starts_with("--detail") && split_option(l).0 == "--detail" && l.contains("complete"));
    if offers {
        vec!["--detail".into(), "complete".into()]
    } else {
        vec![]
    }
}

/// The help can read a headerless raw binary (`--target-format raw-binary`).
pub fn takes_raw_binary(help: &str) -> bool {
    help.lines().map(str::trim).any(|l| l.starts_with("--target-format") && l.contains("raw-binary"))
}

/// One fixture of a bank's manifest.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct BankEntry {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub file: String,
    /// A second file of the same type, for a command's second input.
    #[serde(default)]
    pub file2: Option<String>,
    /// Words in an argument's help text that pick this fixture.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// The built-in ELF (the box's /bin/true); sets its place in the order.
    #[serde(default)]
    pub builtin: bool,
    /// Values for word positionals when this fixture is the input
    /// (`classname` -> a class that is in the APK).
    #[serde(default)]
    pub words: HashMap<String, String>,
}

/// Headerless raw-binary input: a file, an address in it, and the flags.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct RawProfile {
    pub file: String,
    pub address: String,
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct Manifest {
    #[serde(default)]
    fixtures: Vec<BankEntry>,
    #[serde(default)]
    raw_binary: Option<RawProfile>,
    #[serde(default)]
    no_fixture: Vec<String>,
}

/// A cartridge's fixture bank (empty: every file input gets the ELF).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Bank {
    pub dir: PathBuf,
    /// In priority order: the first entry whose keyword the help names wins.
    pub fixtures: Vec<BankEntry>,
    pub raw: Option<RawProfile>,
    /// Words that name an input type the bank has no file for.
    pub none: Vec<String>,
}

/// Where a cartridge's fixture bank lives: `$DOS_COMPILE_FIXTURES/<slug>`,
/// else `compile-fixtures/<slug>` beside the workspaces root (outside every
/// skill library).
pub fn fixtures_dir(root: &Path, slug: &str) -> PathBuf {
    match std::env::var(FIXTURES_ENV) {
        Ok(d) if !d.trim().is_empty() => PathBuf::from(d).join(slug),
        _ => root.parent().unwrap_or(root).join("compile-fixtures").join(slug),
    }
}

/// Which fixture an argument's help text picks.
#[derive(Debug, Clone, PartialEq)]
pub enum Pick<'a> {
    Elf,
    Bank(&'a BankEntry),
    /// The help names a type the bank has no file for.
    None(String),
}

/// `kw` appears in `text` (both lowercase) not glued to a letter or digit
/// before it ("elf" matches "ELF32" but not "self").
fn has_kw(text: &str, kw: &str) -> bool {
    if kw.is_empty() {
        return false;
    }
    let starts_alnum = kw.starts_with(|c: char| c.is_ascii_alphanumeric());
    let mut from = 0;
    while let Some(i) = text[from..].find(kw) {
        let at = from + i;
        if !starts_alnum || !text[..at].ends_with(|c: char| c.is_ascii_alphanumeric()) {
            return true;
        }
        from = at + kw.len();
    }
    false
}

impl Bank {
    /// Read `<dir>/manifest.json`, keeping only fixtures whose files are
    /// there. A missing or bad manifest is an empty bank.
    pub fn load(dir: &Path) -> Bank {
        let m: Manifest = std::fs::read_to_string(dir.join("manifest.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let ok = |f: &str| !f.is_empty() && !f.contains('/') && !f.starts_with('.') && dir.join(f).is_file();
        let fixtures = m
            .fixtures
            .into_iter()
            .filter(|e| e.builtin || ok(&e.file))
            .map(|mut e| {
                if e.file2.as_deref().is_some_and(|f| !ok(f)) {
                    e.file2 = None;
                }
                e.keywords = e.keywords.iter().map(|k| k.to_lowercase()).collect();
                e.words = e.words.into_iter().map(|(k, v)| (k.to_lowercase(), v)).collect();
                e
            })
            .collect();
        let raw = m.raw_binary.filter(|r| ok(&r.file) && !r.address.is_empty());
        Bank { dir: dir.to_path_buf(), fixtures, raw, none: m.no_fixture.into_iter().map(|k| k.to_lowercase()).collect() }
    }

    /// Bank files on disk (for the log).
    pub fn files(&self) -> usize {
        self.fixtures.iter().filter(|e| !e.builtin).count()
    }

    /// The fixture an argument's description asks for.
    pub fn pick(&self, desc: &str) -> Pick<'_> {
        let d = desc.to_lowercase();
        let has_builtin = self.fixtures.iter().any(|e| e.builtin);
        if !has_builtin && has_kw(&d, "elf") {
            return Pick::Elf;
        }
        for e in &self.fixtures {
            if e.keywords.iter().any(|k| has_kw(&d, k)) {
                return if e.builtin { Pick::Elf } else { Pick::Bank(e) };
            }
        }
        if let Some(k) = self.none.iter().find(|k| has_kw(&d, k)) {
            return Pick::None(k.clone());
        }
        Pick::Elf
    }
}

/// The run plan for one command: the positionals passed (with their
/// fixtures), flags only the verify passes (raw-binary), and flags run.sh
/// always passes (`--detail complete`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    pub pos: Vec<Pos>,
    pub args: Vec<Arg>,
    /// Passed by verify.sh after the positionals (run.sh forwards them).
    pub extra: Vec<String>,
    /// Baked into run.sh.
    pub defaults: Vec<String>,
}

impl Plan {
    /// The first file input: what the output must stay tied to.
    pub fn primary(&self) -> Option<&Fx> {
        self.args.iter().find_map(|a| if let Arg::File(f) = a { Some(f) } else { None })
    }
    /// Bank files the run needs staged.
    pub fn bank_files(&self) -> Vec<String> {
        let mut v: Vec<String> = self.args.iter().filter_map(|a| if let Arg::File(f) = a { f.from_box.is_none().then(|| f.name.clone()) } else { None }).collect();
        v.dedup();
        v
    }
}

const NO_FIXTURE_NAMES: &[&str] = &["url", "host", "port", "pid", "device", "serial", "address", "apk", "jar", "dex", "ipa", "zip", "json", "scenario", "config", "manifest", "id", "key", "token"];
const DIR_NAMES: &[&str] = &["dir", "folder", "root", "project", "repo", "workspace"];
const FILE_NAMES: &[&str] = &["path", "file", "binary", "bin", "target", "input", "elf", "exe", "executable", "left", "right", "before", "after", "sample", "program"];
const WORD_NAMES: &[&str] = &["symbol", "function", "name", "query", "pattern", "text"];

/// A positional that takes a code address or a procedure.
fn is_address(p: &Pos) -> bool {
    p.name == "address" || p.name == "procedure"
}

/// Arguments for every positional the run passes, or why there are none.
/// Optional positionals are passed only when the help says "Supply at
/// least one of the positional ...". File inputs get the fixture their help
/// text names; an address gets the raw-binary profile when the command can
/// read raw binaries.
pub fn plan_args(pos: &[Pos], help: &str, bank: &Bank) -> Result<Plan, String> {
    let take: Vec<Pos> = pos.iter().filter(|p| !p.optional || p.desc.to_lowercase().contains("supply at least one of the positional")).cloned().collect();
    let raw = bank.raw.as_ref().filter(|_| takes_raw_binary(help) && take.iter().any(is_address));
    let mut args = vec![];
    let mut files = 0usize;
    let mut elves = 0usize;
    let mut used: Vec<String> = vec![];
    let mut primary: Option<&BankEntry> = None;
    for p in &take {
        let n = p.name.as_str();
        let d = p.desc.to_lowercase();
        let has = |ks: &[&str]| ks.iter().any(|k| n.contains(k));
        let abs = d.contains("absolute");
        let a = if let Some(first) = n.contains('|').then(|| n.split('|').next().unwrap_or("").trim().to_string()) {
            // A choice list (`<raw|hex>`): its first value, never a file.
            if first.is_empty() {
                return Err(format!("no safe fixture for <{n}>"));
            }
            Arg::Word(first)
        } else if is_address(p) {
            match raw {
                Some(r) => Arg::Word(r.address.clone()),
                None => return Err(format!("no safe fixture for <{n}>")),
            }
        } else if has(NO_FIXTURE_NAMES) {
            return Err(format!("no safe fixture for <{n}>"));
        } else if has(DIR_NAMES) && (n.contains("output") || d.contains("absent") || d.contains("must not exist") || d.contains("new or empty")) {
            Arg::NewDir { abs }
        } else if has(DIR_NAMES) {
            Arg::Dir
        } else if has(FILE_NAMES) || n == "a" || n == "b" {
            files += 1;
            if let (Some(r), 1) = (raw, files) {
                Arg::File(Fx { name: r.file.clone(), from_box: None, abs })
            } else if d.contains("directory") && !d.contains("file") {
                files -= 1;
                Arg::Dir
            } else {
                match bank.pick(&p.desc) {
                    Pick::Elf => {
                        elves += 1;
                        Arg::File(Fx { abs, ..Fx::elf(elves - 1) })
                    }
                    Pick::Bank(e) => {
                        let name = match &e.file2 {
                            Some(f2) if used.contains(&e.file) => f2.clone(),
                            _ => e.file.clone(),
                        };
                        used.push(name.clone());
                        primary.get_or_insert(e);
                        Arg::File(Fx { name, from_box: None, abs })
                    }
                    Pick::None(k) => return Err(format!("no fixture in the bank for <{n}> ({k}: {})", p.desc.chars().take(80).collect::<String>())),
                }
            }
        } else if has(WORD_NAMES) {
            let w = primary.and_then(|e| e.words.get(n).cloned()).unwrap_or_else(|| {
                if d.contains("hexadecimal byte") {
                    "c3".into()
                } else if d.contains("swift mangled") {
                    "$sSiN".into()
                } else {
                    "main".into()
                }
            });
            Arg::Word(w)
        } else {
            return Err(format!("no safe fixture for <{n}>"));
        };
        args.push(a);
    }
    if files > 2 {
        return Err("more than two file inputs".into());
    }
    Ok(Plan { pos: take, args, extra: raw.map(|r| r.flags.clone()).unwrap_or_default(), defaults: detail_flags(help) })
}

/// One argument as shell text, relative to the run's working folder.
fn arg_shell(a: &Arg) -> String {
    let rel = |abs: bool, n: &str| if abs { format!("\"$PWD\"/{}", shq(n)) } else { shq(n) };
    match a {
        Arg::File(f) => rel(f.abs, &f.name),
        Arg::Dir => shq(FX_DIR),
        Arg::NewDir { abs } => rel(*abs, FX_NEW),
        Arg::Word(w) => shq(w),
    }
}

/// One argument as plain text (for docs).
fn arg_word(a: &Arg) -> &str {
    match a {
        Arg::File(f) => &f.name,
        Arg::Dir => FX_DIR,
        Arg::NewDir { .. } => FX_NEW,
        Arg::Word(w) => w,
    }
}

fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn argv_shell(plan: &Plan) -> String {
    plan.args.iter().map(arg_shell).chain(plan.extra.iter().chain(&plan.defaults).map(|s| shq(s))).collect::<Vec<_>>().join(" ")
}

/// The node script both the compile run and verify.sh use to read a JSON
/// result: prints a summary (kind, top-level keys with types, input ties).
/// argv (after `node -e`): out.json, fixture sha256, fixture size, fixture name.
pub const SUMMARY_JS: &str = r#"const fs=require("fs");const a=process.argv;let j;try{j=JSON.parse(fs.readFileSync(a[1],"utf8"))}catch(e){console.log(JSON.stringify({ok:false,why:"not JSON"}));process.exit(0)}const t=x=>x===null?"null":Array.isArray(x)?"array":typeof x;const s=JSON.stringify(j);const ties=[];if(a[4]&&s.includes(a[4]))ties.push("name");if(a[2]&&s.includes(a[2]))ties.push("sha256");const sz=Number(a[3]);const hasNum=x=>{if(typeof x==="number")return x===sz;if(x&&typeof x==="object")return Object.values(x).some(hasNum);return false};if(sz>0&&hasNum(j))ties.push("size");const keys=(j&&typeof j==="object"&&!Array.isArray(j))?Object.keys(j).map(k=>[k,t(j[k])]):[];console.log(JSON.stringify({ok:true,kind:t(j),keys,ties,preview:s.slice(0,1500)}))"#;

/// Shell that puts the plan's fixtures in the current folder.
fn stage_shell(plan: &Plan) -> String {
    let mut s = String::new();
    let mut seen: Vec<&str> = vec![];
    for a in &plan.args {
        match a {
            Arg::File(f) if !seen.contains(&f.name.as_str()) => {
                seen.push(&f.name);
                match &f.from_box {
                    Some(p) => s.push_str(&format!("cp {} {}; ", shq(p), shq(&f.name))),
                    None => s.push_str(&format!("cp {} {}; ", shq(&format!("/out/{FX_STAGE}/{}", f.name)), shq(&f.name))),
                }
            }
            Arg::Dir if !seen.contains(&FX_DIR) => {
                seen.push(FX_DIR);
                s.push_str(&format!("mkdir -p {FX_DIR}; printf 'fixture\\n' > {FX_DIR}/README.txt; "));
            }
            _ => {}
        }
    }
    s
}

/// The in-box script that runs one command on its fixtures.
/// Prints `@@HELP`, `@@CODE`, `@@ERR`, `@@OUT`, `@@SUM` sections.
pub fn run_script(bin: &str, cmd: &str, plan: &Plan, with_format: bool) -> String {
    let cmd_words = cmd.split_whitespace().map(shq).collect::<Vec<_>>().join(" ");
    let argv = argv_shell(plan);
    let fmt = if with_format { " --format json" } else { "" };
    let prim = plan.primary().map(|f| f.name.clone()).unwrap_or_else(|| FX_FILE.into());
    format!(
        "W=$(mktemp -d); cd \"$W\" || exit 0; B=$(command -v {bin} 2>/dev/null || echo /cartridge/.dos/bin/{bin}); \
{stage}\
command -v node >/dev/null || {{ echo '@@NONODE'; exit 0; }}; \
echo '@@HELP'; timeout 20 \"$B\" {cmd_words} --help 2>&1 | head -n 200; \
timeout {RUN_SECS} \"$B\" {cmd_words} {argv}{fmt} > out.json 2> err.txt; echo \"@@CODE $?\"; \
echo '@@ERR'; head -c 2000 err.txt; echo; \
echo '@@OUT'; head -c 1500 out.json; echo; \
sha=$(sha256sum {p} | cut -d' ' -f1); sz=$(stat -c %s {p}); \
echo \"@@SUM $(node -e {js} out.json \"$sha\" \"$sz\" {p})\"; \
cd /; rm -rf \"$W\"",
        bin = bin,
        stage = stage_shell(plan),
        p = shq(&prim),
        js = shq(SUMMARY_JS),
    )
}

/// The help-only probe (no run) to read usage before planning arguments.
pub fn help_script(bin: &str, cmd: &str) -> String {
    let cmd_words = cmd.split_whitespace().map(shq).collect::<Vec<_>>().join(" ");
    format!("B=$(command -v {bin} 2>/dev/null || echo /cartridge/.dos/bin/{bin}); timeout 20 \"$B\" {cmd_words} --help 2>&1 | head -n 200")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub help: String,
    pub code: Option<i32>,
    pub err: String,
    /// The head of stdout (REA prints its error envelope there).
    pub out: String,
    pub summary: Option<Value>,
    pub no_node: bool,
}

pub fn parse_run(out: &str) -> Run {
    let no_node = out.contains("@@NONODE");
    let sect = |tag: &str| -> String {
        let Some(i) = out.find(tag) else { return String::new() };
        let after = &out[i + tag.len()..];
        let end = ["@@HELP", "@@CODE", "@@ERR", "@@OUT", "@@SUM"].iter().filter_map(|t| after.find(t)).min().unwrap_or(after.len());
        after[..end].trim().to_string()
    };
    let code = out.find("@@CODE ").and_then(|i| out[i + 7..].split_whitespace().next()).and_then(|c| c.parse().ok());
    let summary = out.find("@@SUM ").and_then(|i| out[i + 6..].lines().next()).and_then(|l| serde_json::from_str::<Value>(l.trim()).ok());
    Run { help: sect("@@HELP"), code, err: sect("@@ERR"), out: sect("@@OUT"), summary, no_node }
}

/// Why a run failed, for P2's goal line: stderr, else the error the JSON
/// on stdout carries (`code: message`), else the head of stdout. REA prints
/// its error envelope on stdout; the head may be cut, so a cut envelope is
/// still read for its "code" and "message".
pub fn fail_reason(run: &Run) -> String {
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect::<String>();
    if !run.err.trim().is_empty() {
        return squash(&run.err);
    }
    let out = run.out.trim();
    let (code, msg) = match serde_json::from_str::<Value>(out) {
        Ok(j) => {
            let e = j.get("error");
            let field = |k: &str| e.and_then(|e| e.get(k)).and_then(Value::as_str).or_else(|| j.get(k).and_then(Value::as_str)).map(String::from);
            (field("code"), field("message").or_else(|| e.and_then(Value::as_str).map(String::from)))
        }
        Err(_) => (json_str_field(out, "code"), json_str_field(out, "message")),
    };
    match (code, msg) {
        (Some(c), Some(m)) => squash(&format!("{c}: {m}")),
        (None, Some(m)) => squash(&m),
        _ => squash(out),
    }
}

/// The first `"key":"value"` string in (possibly cut) JSON text.
fn json_str_field(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let i = text.find(&pat)? + pat.len();
    let mut v = String::new();
    let mut esc = false;
    for c in text[i..].chars() {
        match (esc, c) {
            (true, c) => {
                v.push(c);
                esc = false;
            }
            (false, '\\') => esc = true,
            (false, '"') => return Some(v),
            (false, c) => v.push(c),
        }
    }
    None
}

/// The verify plan a good run yields: (keys with types, the tie to check).
pub fn verify_plan(sum: &Value) -> Result<(Vec<(String, String)>, String), String> {
    if sum.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(sum.get("why").and_then(Value::as_str).unwrap_or("bad output").to_string());
    }
    let kind = sum.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind != "object" && kind != "array" {
        return Err(format!("output is a JSON {kind}, not an object or array"));
    }
    let keys: Vec<(String, String)> = sum
        .get("keys")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|p| Some((p.get(0)?.as_str()?.to_string(), p.get(1)?.as_str()?.to_string()))).take(MAX_KEYS).collect())
        .unwrap_or_default();
    let ties: Vec<&str> = sum.get("ties").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    // Strongest tie first: the content hash, then the name, then the size.
    let tie = ["sha256", "name", "size"].into_iter().find(|t| ties.contains(t)).ok_or("no output value is tied to the input (name, sha256 or size)")?;
    Ok((keys, tie.to_string()))
}

/// scripts/run.sh for a compiled command: the positionals, then any extra
/// options the caller gives, then the plan's fixed options.
pub fn run_sh(bin: &str, cmd: &str, plan: &Plan, with_format: bool) -> String {
    let cmd_words = cmd.split_whitespace().map(shq).collect::<Vec<_>>().join(" ");
    let n = plan.args.len();
    let mut argv = (1..=n).map(|i| format!("\"${i}\"")).collect::<Vec<_>>();
    argv.push(format!("\"${{@:{}}}\"", n + 1));
    argv.extend(plan.defaults.iter().map(|s| shq(s)));
    let usage = plan
        .args
        .iter()
        .map(|a| match a {
            Arg::File(_) => "<file>",
            Arg::Dir => "<dir>",
            Arg::NewDir { .. } => "<new-dir>",
            Arg::Word(_) => "<word>",
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "#!/usr/bin/env bash\n# Usage: run.sh {usage} [options]\n# Runs `{bin} {cmd}` and prints its JSON result.\nset -euo pipefail\nB=$(command -v {bin} 2>/dev/null || echo /cartridge/.dos/bin/{bin})\n\"$B\" {cmd_words} {}{}\n",
        argv.join(" "),
        if with_format { " --format json" } else { "" }
    )
}

/// scripts/verify.sh, per the compiler verify standard, tied to the plan's
/// first file input.
pub fn verify_sh(plan: &Plan, keys: &[(String, String)], tie: &str) -> String {
    let argv = plan.args.iter().map(arg_shell).chain(plan.extra.iter().map(|s| shq(s))).collect::<Vec<_>>().join(" ");
    let prim = shq(&plan.primary().map(|f| f.name.clone()).unwrap_or_else(|| FX_FILE.into()));
    let keys_js = serde_json::to_string(keys).unwrap_or_else(|_| "[]".into());
    let check = format!(
        "const fs=require(\"fs\");const a=process.argv;const j=JSON.parse(fs.readFileSync(a[1],\"utf8\"));const t=x=>x===null?\"null\":Array.isArray(x)?\"array\":typeof x;\
for(const [k,ty] of {keys_js}){{if(!(k in j))throw new Error(\"missing key \"+k);if(t(j[k])!==ty)throw new Error(\"key \"+k+\" is \"+t(j[k])+\" not \"+ty)}}\
const s=JSON.stringify(j);const tie={tie:?};\
if(tie===\"sha256\"&&!s.includes(a[2]))throw new Error(\"output lost the input sha256\");\
if(tie===\"name\"&&!s.includes(a[4]))throw new Error(\"output lost the input name\");\
if(tie===\"size\"){{const n=Number(a[3]);const f=x=>typeof x===\"number\"?x===n:(x&&typeof x===\"object\"?Object.values(x).some(f):false);if(!f(j))throw new Error(\"output lost the input size\")}}"
    );
    format!(
        "#!/usr/bin/env bash\n# Compiled verify: real command on the fixture; exit 0, JSON, keys and types, a value tied to the input ({tie}).\nset -euo pipefail\nS=$(cd \"$(dirname \"$0\")\" && pwd)\nD=$(cd \"$S/..\" && pwd)\nT=$(mktemp -d); trap 'rm -rf \"$T\"' EXIT\ncp -r \"$D/assets/.\" \"$T/\"\ncd \"$T\"\nbash \"$S/run.sh\" {argv} > \"$T/out.json\"\nsha=$(sha256sum {prim} | cut -d' ' -f1)\nsz=$(stat -c %s {prim})\nnode -e {} \"$T/out.json\" \"$sha\" \"$sz\" {prim}\necho OK\n",
        shq(&check)
    )
}

/// A skill name for `<bin> <cmd>`, in the Agent Skills form.
pub fn skill_name(bin: &str, cmd: &str) -> String {
    let raw = format!("{bin}-{cmd}").to_lowercase();
    let mut s = String::new();
    for c in raw.chars() {
        let c = if c.is_ascii_alphanumeric() { c } else { '-' };
        if !(c == '-' && (s.is_empty() || s.ends_with('-'))) {
            s.push(c);
        }
    }
    s.trim_end_matches('-').chars().take(64).collect::<String>().trim_end_matches('-').to_string()
}

fn yaml_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// SKILL.md for a compiled command.
#[allow(clippy::too_many_arguments)]
pub fn skill_md(name: &str, vein: &str, bin: &str, cmd: &str, what: &str, plan: &Plan, help: &str, keys: &[(String, String)], preview: &str, with_format: bool) -> String {
    let what = what.trim().trim_end_matches('.');
    let what = if what.is_empty() { format!("Runs `{bin} {cmd}`") } else { what.to_string() };
    let fmt = if with_format { " --format json" } else { "" };
    let placeholders = plan.pos.iter().map(|p| format!("<{}>", p.name)).collect::<Vec<_>>().join(" ");
    let fixed = plan.defaults.join(" ");
    let call = format!("{bin} {cmd} {placeholders}{}{fmt}", if fixed.is_empty() { String::new() } else { format!(" {fixed}") });
    let mut desc = format!("{what}. Runs `{bin} {cmd}` and returns its JSON result. Use when you need to {} with {bin}, or someone asks for `{bin} {cmd}`.", lower_first(&what));
    desc = desc.chars().take(1000).collect();
    let inputs = if plan.args.is_empty() {
        "- none\n".to_string()
    } else {
        plan.pos
            .iter()
            .zip(&plan.args)
            .map(|(p, a)| {
                let kind = match a {
                    Arg::File(_) => "a file to analyze",
                    Arg::Dir => "a folder",
                    Arg::NewDir { .. } => "a folder that does not exist yet (it is created)",
                    Arg::Word(_) => "a word, name or value",
                };
                if p.desc.is_empty() {
                    format!("- `<{}>`: {kind}\n", p.name)
                } else {
                    format!("- `<{}>`: {} ({kind})\n", p.name, p.desc)
                }
            })
            .collect()
    };
    let keys_line = if keys.is_empty() { "a JSON value".to_string() } else { format!("a JSON object with {}", keys.iter().map(|(k, t)| format!("`{k}` ({t})")).collect::<Vec<_>>().join(", ")) };
    let help_block: String = help.lines().take(80).collect::<Vec<_>>().join("\n");
    let example_args = plan.args.iter().map(arg_word).chain(plan.extra.iter().map(String::as_str)).collect::<Vec<_>>().join(" ");
    let prim = plan.primary().map(|f| f.name.clone()).unwrap_or_else(|| FX_FILE.into());
    let extra_note = if plan.extra.is_empty() { String::new() } else { format!("\n   The example input is read with `{}`.", plan.extra.join(" ")) };
    format!(
        "---\nname: {name}\ndescription: {}\ncompatibility: {bin} on PATH (or /cartridge/.dos/bin/{bin}), node\nmetadata:\n  skillbridge-vein: {}\n  skillbridge-author: compiler\n---\n\n# {bin} {cmd}\n\n## When to use\n{what}.\n\n## Setup\n`{bin}` on PATH, or `/cartridge/.dos/bin/{bin}`.\n\n## Steps\n1. Run `{call}`\n   (or `bash scripts/run.sh {placeholders} [options]`; extra options go after the inputs).{extra_note}\n2. Read the JSON it prints.\n\n## Inputs\n{inputs}\n## Options (from `{bin} {cmd} --help`)\n```\n{help_block}\n```\n\n## Outputs\n{keys_line}.\n\n## Example\n`{bin} {cmd} {example_args}{}{fmt}` on the fixture `assets/{prim}` printed (cut):\n```json\n{}\n```\n\n## Edge cases\n- A non-zero exit means the input was rejected; the reason is on stderr, or in the JSON error printed on stdout.\n- See the options above for output size limits and other formats.\n",
        yaml_str(&desc),
        yaml_str(vein),
        if fixed.is_empty() { String::new() } else { format!(" {fixed}") },
        preview.chars().take(1200).collect::<String>(),
    )
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// How one compile ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The skill folder written (name).
    Wrote(String),
    /// Why it couldn't, for P2's goal line.
    Fail(String),
}

/// Copy the plan's bank files into `<out>/.compile-fx/` (the box sees it as
/// /out/.compile-fx). The stage is never under /out/skills.
pub fn stage_bank(bank: &Bank, plan: &Plan, stage: &Path) -> std::io::Result<()> {
    let files = plan.bank_files();
    if files.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(stage)?;
    for f in files {
        std::fs::copy(bank.dir.join(&f), stage.join(&f))?;
    }
    Ok(())
}

/// Compile one command vein (`path` = "<bin> <cmd>") into out_skills.
/// `what` is the command's one-line help description; `bank` the
/// cartridge's fixture bank (may be empty).
#[allow(clippy::too_many_arguments)]
pub async fn compile(sandbox: &SandboxManager, id: &str, slug: &str, out_skills: &Path, path: &str, what: &str, taken: &[String], bank: &Bank) -> Outcome {
    let mut it = path.splitn(2, ' ');
    let bin = it.next().unwrap_or("").to_string();
    let cmd = it.next().unwrap_or("").trim().to_string();
    if bin.is_empty() || cmd.is_empty() || !bin.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) {
        return Outcome::Fail("not a `<bin> <command>` vein".into());
    }
    let help = match sandbox.exec(id, &help_script(&bin, &cmd)).await {
        Ok(r) => r.output,
        Err(e) => return Outcome::Fail(format!("box: {e}")),
    };
    let Some(pos) = usage_positionals(&help, &bin, &cmd) else { return Outcome::Fail("usage line has a sub-command or no usage line".into()) };
    let req = required_options(&help);
    if !req.is_empty() {
        return Outcome::Fail(format!("needs required options {}", req.join(" ")));
    }
    let plan = match plan_args(&pos, &help, bank) {
        Ok(p) => p,
        Err(e) => return Outcome::Fail(e),
    };
    let Some(prim) = plan.primary().map(|f| f.name.clone()) else {
        return Outcome::Fail("takes no file input, so no output value can be tied to the input".into());
    };
    let stage = out_skills.parent().unwrap_or(out_skills).join(FX_STAGE);
    if let Err(e) = stage_bank(bank, &plan, &stage) {
        let _ = std::fs::remove_dir_all(&stage);
        return Outcome::Fail(format!("could not stage the fixture {prim}: {e}"));
    }
    let mut with_format = help.contains("--format");
    let first = sandbox.exec_for(id, &run_script(&bin, &cmd, &plan, with_format), RUN_SECS + 40).await;
    let mut run = match first {
        Ok(r) => parse_run(&r.output),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&stage);
            return Outcome::Fail(format!("box: {e}"));
        }
    };
    if with_format && run.code != Some(0) && run.err.to_lowercase().contains("format") {
        with_format = false;
        if let Ok(r) = sandbox.exec_for(id, &run_script(&bin, &cmd, &plan, false), RUN_SECS + 40).await {
            run = parse_run(&r.output);
        }
    }
    let _ = std::fs::remove_dir_all(&stage);
    if run.no_node {
        return Outcome::Fail("no node in the box for the JSON checks".into());
    }
    if run.code != Some(0) {
        return Outcome::Fail(format!("exit {} on {prim}: {}", run.code.map(|c| c.to_string()).unwrap_or("?".into()), fail_reason(&run)));
    }
    let Some(sum) = run.summary.as_ref() else { return Outcome::Fail("no JSON summary".into()) };
    let (keys, tie) = match verify_plan(sum) {
        Ok(x) => x,
        Err(e) => return Outcome::Fail(format!("{e} (input {prim})")),
    };
    let mut name = skill_name(&bin, &cmd);
    if taken.contains(&name) || out_skills.join(&name).exists() {
        name = skill_name(&bin, &format!("{cmd}-cmd"));
        if taken.contains(&name) || out_skills.join(&name).exists() {
            return Outcome::Fail("skill name taken".into());
        }
    }
    let dir = out_skills.join(&name);
    let preview = sum.get("preview").and_then(Value::as_str).unwrap_or("");
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir.join("scripts"))?;
        std::fs::create_dir_all(dir.join("assets"))?;
        std::fs::write(dir.join("SKILL.md"), skill_md(&name, path, &bin, &cmd, what, &plan, &help, &keys, preview, with_format))?;
        std::fs::write(dir.join("scripts").join("run.sh"), run_sh(&bin, &cmd, &plan, with_format))?;
        std::fs::write(dir.join("scripts").join("verify.sh"), verify_sh(&plan, &keys, &tie))?;
        // Bank fixtures: the skill keeps its own copy.
        for f in plan.bank_files() {
            std::fs::copy(bank.dir.join(&f), dir.join("assets").join(&f))?;
        }
        Ok(())
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_dir_all(&dir);
        return Outcome::Fail(format!("write: {e}"));
    }
    // Live follow: the Workbench shows host-side writes like box writes.
    for f in ["SKILL.md", "scripts/run.sh", "scripts/verify.sh"] {
        crate::agent_events::skill_file_written(id, slug, &name, f);
    }
    // Box-made fixtures (its own /bin/true) and the folder fixture, into /out.
    let mut fx = String::new();
    for a in &plan.args {
        match a {
            Arg::File(Fx { name: n, from_box: Some(src), .. }) => fx.push_str(&format!(" && cp {} \"$D\"/{}", shq(src), shq(n))),
            Arg::Dir => fx.push_str(&format!(" && mkdir -p \"$D/{FX_DIR}\" && printf 'fixture\\n' > \"$D/{FX_DIR}/README.txt\"")),
            _ => {}
        }
    }
    if fx.is_empty() {
        return Outcome::Wrote(name);
    }
    let fx = format!("D=/out/skills/{name}/assets; mkdir -p \"$D\"{fx} && echo FX_OK");
    match sandbox.exec(id, &fx).await {
        Ok(r) if r.output.contains("FX_OK") => Outcome::Wrote(name),
        _ => {
            let _ = std::fs::remove_dir_all(&dir);
            Outcome::Fail("could not stage the fixtures".into())
        }
    }
}

/// Better description text for compiled skills from the cheap model, one
/// call for up to ten. Returns (name, description) pairs that pass the
/// spec's checks (a "Use when", at most 1024 chars, names the command).
pub fn describe_prompt(items: &[(String, String, String)]) -> String {
    let mut p = String::from("For each CLI command below, write one Agent Skills `description` (max 900 characters): what it does in one or two plain sentences, then `Use when ...` with the words a user would say. Use only the help text given; never invent flags. Answer with a JSON object {\"<skill name>\": \"<description>\"} and nothing else.\n");
    for (name, cmd, help) in items {
        p.push_str(&format!("\n### {name} (`{cmd}`)\n{}\n", help.lines().take(40).collect::<Vec<_>>().join("\n")));
    }
    p
}

pub fn parse_descriptions(text: &str, items: &[(String, String, String)]) -> Vec<(String, String)> {
    let (Some(s), Some(e)) = (text.find('{'), text.rfind('}')) else { return vec![] };
    let Ok(v) = serde_json::from_str::<Value>(&text[s..=e]) else { return vec![] };
    items
        .iter()
        .filter_map(|(name, cmd, _)| {
            let d = v.get(name)?.as_str()?.trim().to_string();
            let cmd_word = cmd.split_whitespace().last().unwrap_or("");
            (d.len() <= 1024 && d.contains("Use when") && d.contains(cmd_word)).then(|| (name.clone(), d))
        })
        .collect()
}

/// Replace the description line in a compiled SKILL.md.
pub fn set_description(md: &str, desc: &str) -> String {
    md.lines().map(|l| if l.starts_with("description: ") { format!("description: {}", yaml_str(desc)) } else { l.to_string() }).collect::<Vec<_>>().join("\n") + "\n"
}


#[cfg(test)]
mod tests {
    use super::*;

    const HELP: &str = "rea scan — Scan a binary\n\nUsage: rea scan <path> [options]\n\nArguments:\n  path  Local ELF32/ELF64 image\n\nOptions:\n  --detail <complete|summary>  Omit\n  --format <toon|json|md>  Output format\n";

    // Real REA help lines (rea.command_help.json, Dec 2026).
    const PE_IMPORTS: &str = "rea inspect-pe-imports — Inspect PE import\n\nUsage: rea inspect-pe-imports <path> [options]\n\nArguments:\n  path  Local PE32/PE32+ image\n\nOptions:\n  --max-dlls <value>           Maximum import and delay-load descriptors to examine; exceeding the budget fails without partial success (default: 256)\n  --detail <complete|summary>  Omit for complete Evidence when it fits the agent result budget (32768 compact JSON bytes by default, about 11k tokens) and its summary otherwise; complete always delivers everything; summary needs --evidence_output\n  --evidence_output <string>   Save complete Evidence as a bundle; required for summary delivery. Never overwrites.\n\nGlobal Options:\n  --format <toon|json|yaml|md|jsonl|csv|tsv>  Output format\n";
    const READ_BYTES: &str = "rea read-bytes — Read provider memory bytes\n\nUsage: rea read-bytes <path> <address> [options]\n\nArguments:\n  path     Local executable path\n  address  Exact provider memory address\n\nOptions:\n  --length <value>                                                                            Requested byte count (default: 256)\n  --target-format <dos-com|raw-binary|gamecube-dol>                                           Explicit interpretation: dos-com or raw-binary (headerless), or gamecube-dol (GameCube/Wii DOL, never auto-detected); omission preserves header-based detection\n  --architecture <6502|8051|x86|x86_64|arm|arm64|m68k>                                        Caller-supplied CPU family; required with --target-format raw-binary, must be omitted with gamecube-dol\n  --entry-point <string>                                                                      Caller-supplied code entry address (0xhex), also the load address without --base-address; required with --target-format raw-binary unless --architecture-variant is given, optional with gamecube-dol (must equal the DOL header entry)\n";
    const SEARCH: &str = "rea search — Search every analyzed string\n\nUsage: rea search <path> [pattern] [options]\n\nArguments:\n  path     App or program path\n  pattern  Literal text or regex pattern. Supply at least one of the positional pattern or --pattern.\n\nOptions:\n  --target-format <dos-com|raw-binary|gamecube-dol>  Explicit interpretation\n  --query <string>  Required with search; all non-generic query words must match\n";
    const INSTRUCTIONS: &str = "rea instructions — List instructions\n\nUsage: rea instructions <path> [address] [options]\n\nArguments:\n  path     App or program path\n  address  Procedure name or address. Supply at least one of the positional address or --procedure.\n\nOptions:\n  --target-format <dos-com|raw-binary|gamecube-dol>  Explicit interpretation: dos-com or raw-binary (headerless)\n  --architecture <6502|8051|x86|x86_64|arm|arm64|m68k>  Caller-supplied CPU family; required with --target-format raw-binary, must be omitted with gamecube-dol\n";
    const OBJDUMP: &str = "rea inspect-with-objdump — Inspect\n\nUsage: rea inspect-with-objdump <path> <file_headers|section_headers|symbols|relocations|dwarf|disassemble_all|disassemble> [options]\n\nArguments:\n  path       Path to the local artifact to inspect.\n  operation  GNU-style objdump operation to run.\n\nOptions:\n  --detail <complete|summary>   Omit for complete Evidence\n  --evidence_output <string>    Save complete Evidence as a bundle; required for summary delivery. Never overwrites.\n";
    const EXTRACT_FW: &str = "rea extract-firmware — Extract\n\nUsage: rea extract-firmware <path> <outputDirectory> [options]\n\nArguments:\n  path             Local firmware path; never executed\n  outputDirectory  Absent output directory; parent must exist\n";
    const RECOVER_JS: &str = "rea recover-javascript-sources — Recover\n\nUsage: rea recover-javascript-sources <path> <outputDirectory> [options]\n\nArguments:\n  path             Absolute path to a UTF-8 JavaScript file; never executed\n  outputDirectory  Absolute absent output directory; parent must exist\n";
    const ANDROID_CLASS: &str = "rea inspect-android-class — Inspect\n\nUsage: rea inspect-android-class <path> <className> [options]\n\nArguments:\n  path       Local APK path; the target is never executed\n  className  Exact fully qualified class name\n\nOptions:\n  --overload-index <value>  Explicit zero-based index among same-name methods; required when ambiguous\n";
    const NTFS: &str = "rea inspect-ntfs-journal — Inspect\n\nUsage: rea inspect-ntfs-journal <mftPath> <journalPath> [options]\n\nArguments:\n  mftPath      Acquired NTFS Master File Table stream\n  journalPath  Acquired NTFS change journal data stream\n";
    const MANAGED_CMP: &str = "rea compare-managed-members — Compare\n\nUsage: rea compare-managed-members <leftPath> <rightPath> [options]\n\nArguments:\n  leftPath   Baseline managed PE executable or assembly\n  rightPath  Candidate managed PE executable or assembly\n";

    fn entry(kind: &str, file: &str, kws: &[&str]) -> BankEntry {
        BankEntry { kind: kind.into(), file: file.into(), keywords: kws.iter().map(|k| k.to_string()).collect(), ..Default::default() }
    }

    fn bank() -> Bank {
        let mut apk = entry("apk", "app.apk", &["apk", "aab"]);
        apk.words.insert("classname".into(), "com.example.demo.MainActivity".into());
        let mut managed = entry("managed", "feature.dll", &["managed pe", "assembly"]);
        managed.file2 = Some("Demo.dll".into());
        Bank {
            dir: PathBuf::from("/nonexistent"),
            fixtures: vec![
                entry("core", "crash.core", &["little-endian core"]),
                entry("mft", "mft.bin", &["master file table"]),
                entry("usn", "usnjrnl.bin", &["change journal"]),
                BankEntry { kind: "elf".into(), builtin: true, keywords: vec!["elf".into()], ..Default::default() },
                apk,
                managed,
                entry("pe", "app64.exe", &["pe32", "pe executable", "pe image", "windows pe"]),
                entry("pcap", "demo.pcap", &["pcap", "packet capture"]),
                entry("firmware", "fwgz.bin", &["firmware", "flash dump"]),
                entry("js", "bundle.js", &["javascript file"]),
            ],
            raw: Some(RawProfile { file: "call.bin".into(), address: "0x1000".into(), flags: ["--target-format", "raw-binary", "--architecture", "x86", "--entry-point", "0x1000"].iter().map(|s| s.to_string()).collect() }),
            none: vec!["mach-o".into(), ".app".into(), "json".into()],
        }
    }

    fn plan_of(help: &str, cmd: &str) -> Result<Plan, String> {
        let pos = usage_positionals(help, "rea", cmd).unwrap();
        plan_args(&pos, help, &bank())
    }

    #[test]
    fn reads_positionals_and_required_options() {
        assert_eq!(positionals(HELP, "rea", "scan"), Some(vec!["path".to_string()]));
        assert_eq!(positionals("Usage: rea diff <left> <right> [options]", "rea", "diff"), Some(vec!["left".into(), "right".into()]));
        assert_eq!(positionals("Usage: rea doctor [options]", "rea", "doctor"), Some(vec![]));
        assert_eq!(positionals("Usage: rea mcp add <client>", "rea", "mcp"), None);
        assert_eq!(positionals("no usage here", "rea", "x"), None);
        assert!(required_options(HELP).is_empty());
        assert_eq!(required_options("  --target <t>  The target (required)\n  --x  y"), vec!["--target".to_string()]);
        let p = usage_positionals(SEARCH, "rea", "search").unwrap();
        assert_eq!(p.len(), 2);
        assert!(p[1].optional);
        assert!(p[1].desc.starts_with("Literal text or regex pattern"));
        // Choice-list placeholder: descriptions still line up by position.
        let o = usage_positionals(OBJDUMP, "rea", "inspect-with-objdump").unwrap();
        assert_eq!(o[1].desc, "GNU-style objdump operation to run.");
    }

    #[test]
    fn required_options_on_real_rea_help_lines() {
        // Conditional "required ..." is not a requirement.
        assert!(required_options(PE_IMPORTS).is_empty(), "--evidence_output is required only for summary delivery");
        assert!(required_options(READ_BYTES).is_empty(), "--architecture/--entry-point are required only with raw-binary");
        assert!(required_options(SEARCH).is_empty(), "\"Required with search\" is conditional");
        assert!(required_options(ANDROID_CLASS).is_empty(), "\"required when ambiguous\" is conditional");
        // The one real one.
        let steps = "Options:\n  --pid <value>                    Existing application PID\n  --steps <string>                 Required JSON array of one or more declarative AX actions or waits\n";
        assert_eq!(required_options(steps), vec!["--steps".to_string()]);
        let tf = "  --target-format <esp-flash-image|esp8266-image>  Read the target as an ESP flash dump (esp-flash-image; required with --flash-offset or --partition-table-offset)\n  --client <value>  Agent registration whose readiness is required; repeatable\n";
        assert!(required_options(tf).is_empty());
        assert_eq!(required_options("  --unless-x  Required unless otherwise\n  --rx  Requiredness of y\n"), Vec::<String>::new());
    }

    #[test]
    fn detail_and_raw_flags() {
        assert_eq!(detail_flags(PE_IMPORTS), vec!["--detail".to_string(), "complete".to_string()]);
        assert!(detail_flags(READ_BYTES).is_empty());
        assert!(takes_raw_binary(READ_BYTES));
        assert!(!takes_raw_binary(PE_IMPORTS));
    }

    #[test]
    fn picks_fixtures_by_the_arguments_help() {
        let b = bank();
        assert_eq!(b.pick("Local ELF, Mach-O, or PE image"), Pick::Elf);
        assert_eq!(b.pick("Local ELF32/ELF64 image"), Pick::Elf);
        assert_eq!(b.pick("App or program path"), Pick::Elf);
        assert!(matches!(b.pick("Local APK path; the target is never executed"), Pick::Bank(e) if e.file == "app.apk"));
        assert!(matches!(b.pick("Local PE32/PE32+ image"), Pick::Bank(e) if e.file == "app64.exe"));
        assert!(matches!(b.pick("Managed PE executable or assembly path"), Pick::Bank(e) if e.file == "feature.dll"));
        assert!(matches!(b.pick("Local pcap or pcapng capture file to inspect"), Pick::Bank(e) if e.file == "demo.pcap"));
        assert!(matches!(b.pick("Local Linux ELF64 amd64 or AArch64 little-endian core"), Pick::Bank(e) if e.file == "crash.core"));
        assert_eq!(b.pick("Mach-O or app path"), Pick::None("mach-o".into()));
        assert_eq!(b.pick("Left Evidence bundle JSON path"), Pick::None("json".into()));
        // "elf" never matches inside a word.
        assert_eq!(Bank::default().pick("a self-describing blob"), Pick::Elf);
        assert!(!has_kw("itself", "elf"));
        assert!(has_kw("local elf32/elf64 image", "elf"));
    }

    #[test]
    fn loads_a_bank_and_drops_missing_files() {
        let d = std::env::temp_dir().join(format!("dos-bank-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("app.apk"), b"PK").unwrap();
        std::fs::write(d.join("call.bin"), [0x90u8, 0xc3]).unwrap();
        std::fs::write(
            d.join("manifest.json"),
            r#"{"version":1,"fixtures":[{"type":"elf","builtin":true,"keywords":["ELF"]},{"type":"apk","file":"app.apk","file2":"gone.apk","keywords":["APK"],"words":{"className":"a.B"}},{"type":"pe","file":"gone.exe","keywords":["pe32"]},{"type":"x","file":"../etc/passwd","keywords":["x"]}],"raw_binary":{"file":"call.bin","address":"0x1000","flags":["--target-format","raw-binary"]},"no_fixture":["Mach-O"]}"#,
        )
        .unwrap();
        let b = Bank::load(&d);
        assert_eq!(b.fixtures.len(), 2);
        assert_eq!(b.files(), 1);
        assert_eq!(b.fixtures[1].file2, None);
        assert_eq!(b.fixtures[1].keywords, vec!["apk".to_string()]);
        assert_eq!(b.fixtures[1].words.get("classname").map(String::as_str), Some("a.B"));
        assert_eq!(b.raw.as_ref().map(|r| r.file.as_str()), Some("call.bin"));
        assert_eq!(b.none, vec!["mach-o".to_string()]);
        assert_eq!(Bank::load(&d.join("nope")), Bank { dir: d.join("nope"), ..Default::default() });
        let _ = std::fs::remove_dir_all(&d);
        std::env::remove_var(FIXTURES_ENV);
        assert_eq!(fixtures_dir(Path::new("/var/lib/skillbridge/workspaces"), "rea"), PathBuf::from("/var/lib/skillbridge/compile-fixtures/rea"));
    }

    #[test]
    fn plans_args_for_real_rea_commands() {
        // PE: the bank file, plus --detail complete.
        let p = plan_of(PE_IMPORTS, "inspect-pe-imports").unwrap();
        assert_eq!(p.args, vec![Arg::File(Fx::bank("app64.exe"))]);
        assert_eq!(p.defaults, vec!["--detail".to_string(), "complete".to_string()]);
        assert_eq!(p.primary().unwrap().name, "app64.exe");
        assert_eq!(p.bank_files(), vec!["app64.exe".to_string()]);
        // Address: call.bin with the raw-binary flags (verify-only).
        let p = plan_of(READ_BYTES, "read-bytes").unwrap();
        assert_eq!(p.args, vec![Arg::File(Fx::bank("call.bin")), Arg::Word("0x1000".into())]);
        assert_eq!(p.extra[..2], ["--target-format".to_string(), "raw-binary".to_string()]);
        // "Supply at least one of the positional": the optional one is passed.
        let p = plan_of(SEARCH, "search").unwrap();
        assert_eq!(p.args, vec![Arg::File(Fx::elf(0)), Arg::Word("main".into())]);
        assert!(p.extra.is_empty());
        let p = plan_of(INSTRUCTIONS, "instructions").unwrap();
        assert_eq!(p.args, vec![Arg::File(Fx::bank("call.bin")), Arg::Word("0x1000".into())]);
        // A choice list gets its first value, never a file (the "file" in file_headers).
        let p = plan_of(OBJDUMP, "inspect-with-objdump").unwrap();
        assert_eq!(p.args, vec![Arg::File(Fx::elf(0)), Arg::Word("file_headers".into())]);
        // outputDirectory: a path that doesn't exist yet; absolute when asked.
        let p = plan_of(EXTRACT_FW, "extract-firmware").unwrap();
        assert_eq!(p.args, vec![Arg::File(Fx::bank("fwgz.bin")), Arg::NewDir { abs: false }]);
        let p = plan_of(RECOVER_JS, "recover-javascript-sources").unwrap();
        assert_eq!(p.args, vec![Arg::File(Fx { name: "bundle.js".into(), from_box: None, abs: true }), Arg::NewDir { abs: true }]);
        assert!(run_sh("rea", "x", &p, true).contains("\"$1\" \"$2\" \"${@:3}\""));
        assert!(verify_sh(&p, &[], "name").contains("bash \"$S/run.sh\" \"$PWD\"/'bundle.js' \"$PWD\"/'new-out' >"));
        // A word from the fixture's own manifest entry.
        let p = plan_of(ANDROID_CLASS, "inspect-android-class").unwrap();
        assert_eq!(p.args, vec![Arg::File(Fx::bank("app.apk")), Arg::Word("com.example.demo.MainActivity".into())]);
        // Two inputs of two types; two of one type use file then file2.
        let p = plan_of(NTFS, "inspect-ntfs-journal").unwrap();
        assert_eq!(p.args, vec![Arg::File(Fx::bank("mft.bin")), Arg::File(Fx::bank("usnjrnl.bin"))]);
        let p = plan_of(MANAGED_CMP, "compare-managed-members").unwrap();
        assert_eq!(p.args, vec![Arg::File(Fx::bank("feature.dll")), Arg::File(Fx::bank("Demo.dll"))]);
        // No bank: the old behaviour (ELF, second ELF).
        let pos = usage_positionals("Usage: rea diff <left> <right>", "rea", "diff").unwrap();
        assert_eq!(plan_args(&pos, "", &Bank::default()).unwrap().args, vec![Arg::File(Fx::elf(0)), Arg::File(Fx::elf(1))]);
        // Still refused.
        assert!(plan_of("Usage: rea x <serial>\n\nArguments:\n  serial  Device serial\n", "x").is_err());
        assert!(plan_of("Usage: rea x <path>\n\nArguments:\n  path  Mach-O or app path\n", "x").unwrap_err().contains("mach-o"));
        assert!(plan_of("Usage: rea x <path> <address>\n\nArguments:\n  path  p\n  address  Exact native address\n", "x").is_err(), "no raw-binary support, no address");
        let pos = usage_positionals(READ_BYTES, "rea", "read-bytes").unwrap();
        assert!(plan_args(&pos, READ_BYTES, &Bank::default()).is_err(), "no raw profile in the bank");
        // An existing folder still gets fixture-dir.
        assert_eq!(plan_of("Usage: rea x <project-dir>", "x").unwrap().args, vec![Arg::Dir]);
        assert_eq!(plan_of("Usage: rea x <path>\n\nArguments:\n  path  Local installation directory\n", "x").unwrap().args, vec![Arg::Dir]);
    }

    #[test]
    fn parses_a_run_and_plans_the_verify() {
        let out = "@@HELP\nUsage: rea scan <path>\n@@CODE 0\n@@ERR\n\n@@OUT\n{\"x\":1}\n@@SUM {\"ok\":true,\"kind\":\"object\",\"keys\":[[\"summary\",\"object\"],[\"ok\",\"boolean\"]],\"ties\":[\"name\",\"sha256\"],\"preview\":\"{}\"}\n";
        let r = parse_run(out);
        assert_eq!(r.code, Some(0));
        assert!(r.help.contains("Usage"));
        assert_eq!(r.out, "{\"x\":1}");
        let (keys, tie) = verify_plan(r.summary.as_ref().unwrap()).unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(tie, "sha256");
        let untied = serde_json::json!({"ok":true,"kind":"object","keys":[],"ties":[]});
        assert!(verify_plan(&untied).is_err());
        let scalar = serde_json::json!({"ok":true,"kind":"string","keys":[],"ties":["name"]});
        assert!(verify_plan(&scalar).is_err());
        assert!(verify_plan(&serde_json::json!({"ok":false,"why":"not JSON"})).is_err());
    }

    #[test]
    fn failure_notes_quote_stdout() {
        let r = parse_run("@@CODE 1\n@@ERR\n\n@@OUT\n{\"ok\":false,\"error\":{\"code\":\"INVALID_TARGET\",\"message\":\"not a PE32 image\"}}\n@@SUM {}\n");
        assert_eq!(fail_reason(&r), "INVALID_TARGET: not a PE32 image");
        let r = parse_run("@@CODE 1\n@@ERR\nboom\n@@OUT\n{}\n");
        assert_eq!(fail_reason(&r), "boom");
        let r = parse_run("@@CODE 2\n@@ERR\n\n@@OUT\nplain   text\nerror\n");
        assert_eq!(fail_reason(&r), "plain text error");
        // REA's real envelope: "error" is a title, code and message beside it; cut at 1500 bytes.
        let r = parse_run("@@CODE 1\n@@ERR\n\n@@OUT\n{\"error\":\"Analysis failed\",\"code\":\"provider_unavailable\",\"category\":\"unavailable\",\"message\":\"The selected analysis provider is unavailable.\",\"remediation\":{\"act\n");
        assert_eq!(fail_reason(&r), "provider_unavailable: The selected analysis provider is unavailable.");
        let r = parse_run("@@CODE 1\n@@ERR\n\n@@OUT\n{\"error\":\"Analysis failed\",\"code\":\"x\"}\n");
        assert_eq!(fail_reason(&r), "x: Analysis failed");
    }

    #[test]
    fn verify_meets_the_standard() {
        let plan = Plan { pos: vec![Pos { name: "path".into(), optional: false, desc: String::new() }], args: vec![Arg::File(Fx::elf(0))], ..Default::default() };
        let v = verify_sh(&plan, &[("summary".into(), "object".into())], "sha256");
        assert!(v.contains("set -euo pipefail"));
        assert!(v.contains("bash \"$S/run.sh\" 'fixture.elf'"));
        assert!(v.contains("sha256sum 'fixture.elf'"));
        assert!(v.contains("missing key"));
        assert!(v.contains("output lost the input sha256"));
        assert!(!v.contains("|| true"));
        let r = run_sh("rea", "scan", &plan, true);
        assert!(r.contains("'scan' \"$1\" \"${@:2}\" --format json"));
        assert!(r.starts_with("#!/usr/bin/env bash"));
        // The verify is tied to whichever file was used, with the raw flags.
        let p = plan_of(READ_BYTES, "read-bytes").unwrap();
        let v = verify_sh(&p, &[], "sha256");
        assert!(v.contains("bash \"$S/run.sh\" 'call.bin' '0x1000' '--target-format' 'raw-binary' '--architecture' 'x86' '--entry-point' '0x1000' >"));
        assert!(v.contains("sha256sum 'call.bin'") && !v.contains("fixture.elf"));
        let s = run_script("rea", "read-bytes", &p, true);
        assert!(s.contains("cp '/out/.compile-fx/call.bin' 'call.bin';"));
        assert!(s.contains("echo '@@OUT'"));
        let p = plan_of(PE_IMPORTS, "inspect-pe-imports").unwrap();
        assert!(run_sh("rea", "inspect-pe-imports", &p, true).contains("\"$1\" \"${@:2}\" '--detail' 'complete' --format json"));
    }

    #[test]
    fn names_and_skill_md() {
        assert_eq!(skill_name("rea", "scan"), "rea-scan");
        assert_eq!(skill_name("rea", "match:native  functions"), "rea-match-native-functions");
        let pos = usage_positionals(HELP, "rea", "scan").unwrap();
        let plan = plan_args(&pos, HELP, &Bank::default()).unwrap();
        let md = skill_md("rea-scan", "rea scan", "rea", "scan", "Scan a binary", &plan, HELP, &[("summary".into(), "object".into())], "{\"summary\":{}}", true);
        assert!(md.starts_with("---\nname: rea-scan\ndescription: \"Scan a binary. Runs `rea scan`"));
        assert!(md.contains("Use when you need to scan a binary with rea"));
        assert!(md.contains("skillbridge-author: compiler"));
        assert!(md.contains("on the fixture `assets/fixture.elf`"));
        assert!(md.contains("`<path>`: Local ELF32/ELF64 image (a file to analyze)"));
        assert!(!md.contains("skillbridge-verified"));
        let md2 = set_description(&md, "Scans. Use when x rea scan");
        assert!(md2.contains("description: \"Scans. Use when x rea scan\""));
    }

    #[test]
    fn stages_bank_files_outside_skills() {
        let d = std::env::temp_dir().join(format!("dos-stage-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let bankd = d.join("bank");
        std::fs::create_dir_all(&bankd).unwrap();
        std::fs::write(bankd.join("app64.exe"), b"MZ").unwrap();
        let b = Bank { dir: bankd.clone(), ..bank() };
        let pos = usage_positionals(PE_IMPORTS, "rea", "inspect-pe-imports").unwrap();
        let p = plan_args(&pos, PE_IMPORTS, &b).unwrap();
        let stage = d.join("out").join(FX_STAGE);
        stage_bank(&b, &p, &stage).unwrap();
        assert_eq!(std::fs::read(stage.join("app64.exe")).unwrap(), b"MZ");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The generated scripts, run for real with bash and node against a
    /// fake CLI: the compile run reads it, the verify passes, and a CLI
    /// that drops the input from its output fails the verify. Run with the
    /// ELF default and with a bank fixture.
    #[test]
    fn compiled_scripts_run_end_to_end_with_a_fake_cli() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        if Command::new("node").arg("-v").output().map(|o| !o.status.success()).unwrap_or(true) || !std::path::Path::new("/bin/true").exists() {
            return;
        }
        let d = std::env::temp_dir().join(format!("dos-compile-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = |body: &str| {
            let p = bin.join("rea");
            std::fs::write(&p, format!("#!/usr/bin/env bash\nif [ \"$2\" = \"--help\" ]; then echo 'Usage: rea scan <path> [options]'; echo; echo 'Arguments:'; echo '  path  Local ELF32/ELF64 image'; echo; echo 'Options:'; echo '  --format <json>  Output format'; exit 0; fi\nf=\"$2\"; s=$(sha256sum \"$f\" | cut -d' ' -f1); z=$(stat -c %s \"$f\")\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        fake(r#"printf '{"input":{"path":"%s","sha256":"%s","size":%s},"ok":true}\n' "$f" "$s" "$z""#);
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let sh = |script: &str| Command::new("bash").arg("-c").arg(script).env("PATH", &path).output().unwrap();
        let help = String::from_utf8_lossy(&sh(&help_script("rea", "scan")).stdout).to_string();
        let pos = usage_positionals(&help, "rea", "scan").unwrap();
        let plan = plan_args(&pos, &help, &Bank::default()).unwrap();
        assert_eq!(plan.args, vec![Arg::File(Fx::elf(0))]);
        let out = sh(&run_script("rea", "scan", &plan, true));
        let run = parse_run(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(run.code, Some(0), "{run:?}");
        let (keys, tie) = verify_plan(run.summary.as_ref().unwrap()).unwrap();
        assert_eq!(tie, "sha256");
        assert_eq!(keys, vec![("input".to_string(), "object".to_string()), ("ok".to_string(), "boolean".to_string())]);
        let skill = d.join("rea-scan");
        std::fs::create_dir_all(skill.join("scripts")).unwrap();
        std::fs::create_dir_all(skill.join("assets")).unwrap();
        std::fs::copy("/bin/true", skill.join("assets").join(FX_FILE)).unwrap();
        std::fs::write(skill.join("scripts/run.sh"), run_sh("rea", "scan", &plan, true)).unwrap();
        std::fs::write(skill.join("scripts/verify.sh"), verify_sh(&plan, &keys, &tie)).unwrap();
        let v = Command::new("bash").arg(skill.join("scripts/verify.sh")).env("PATH", &path).output().unwrap();
        assert!(v.status.success(), "verify failed: {}", String::from_utf8_lossy(&v.stderr));
        assert!(String::from_utf8_lossy(&v.stdout).contains("OK"));

        // A bank fixture with raw flags: the verify passes the flags through
        // run.sh and stays tied to that file, not fixture.elf.
        let skill2 = d.join("rea-raw");
        std::fs::create_dir_all(skill2.join("scripts")).unwrap();
        std::fs::create_dir_all(skill2.join("assets")).unwrap();
        std::fs::write(skill2.join("assets").join("call.bin"), [0x90u8, 0x90, 0xc3]).unwrap();
        let rawplan = Plan {
            pos: vec![Pos { name: "path".into(), optional: false, desc: String::new() }, Pos { name: "address".into(), optional: false, desc: String::new() }],
            args: vec![Arg::File(Fx::bank("call.bin")), Arg::Word("0x1000".into())],
            extra: vec!["--target-format".into(), "raw-binary".into()],
            defaults: vec!["--detail".into(), "complete".into()],
        };
        fake(r#"[ "$4 $5 $6 $7" = "--target-format raw-binary --detail complete" ] || exit 9; printf '{"input":{"path":"%s","sha256":"%s"},"ok":true}\n' "$f" "$s""#);
        std::fs::write(skill2.join("scripts/run.sh"), run_sh("rea", "scan", &rawplan, false)).unwrap();
        std::fs::write(skill2.join("scripts/verify.sh"), verify_sh(&rawplan, &keys[..1], "sha256")).unwrap();
        let v = Command::new("bash").arg(skill2.join("scripts/verify.sh")).env("PATH", &path).output().unwrap();
        assert!(v.status.success(), "raw verify failed: {} {}", String::from_utf8_lossy(&v.stdout), String::from_utf8_lossy(&v.stderr));

        // The CLI stops echoing the input: the verify must fail.
        fake(r#"printf '{"input":{"path":"x"},"ok":true}\n'"#);
        let v = Command::new("bash").arg(skill.join("scripts/verify.sh")).env("PATH", &path).output().unwrap();
        assert!(!v.status.success());
        // The CLI exits non-zero: the verify must fail.
        fake("exit 3");
        let v = Command::new("bash").arg(skill.join("scripts/verify.sh")).env("PATH", &path).output().unwrap();
        assert!(!v.status.success());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Dev harness (ignored; never runs in CI): drive the real compiler code
    /// for chosen veins outside the miner. CFIX_MODE=plan writes each vein's
    /// compile run script; CFIX_MODE=skills turns the box outputs
    /// (`<skill>.out`) into skill folders the same way `compile()` does.
    /// Env: CFIX_HELP (rea.command_help.json), CFIX_CMDS (comma list),
    /// CFIX_BANK (fixture bank dir), CFIX_OUT (work dir).
    #[test]
    #[ignore]
    fn dev_compile_harness() {
        let env = |k: &str| std::env::var(k).unwrap_or_default();
        let help: Value = serde_json::from_str(&std::fs::read_to_string(env("CFIX_HELP")).unwrap()).unwrap();
        let helps: HashMap<String, String> = help["command_help"].as_array().unwrap().iter().filter_map(|p| Some((p.get(0)?.as_str()?.to_string(), p.get(1)?.as_str()?.to_string()))).collect();
        let bank = Bank::load(Path::new(&env("CFIX_BANK")));
        let out = PathBuf::from(env("CFIX_OUT"));
        std::fs::create_dir_all(&out).unwrap();
        for c in env("CFIX_CMDS").split(',').map(str::trim).filter(|c| !c.is_empty()) {
            let (bin, cmd) = c.split_once(' ').unwrap();
            let h = &helps[c];
            let name = skill_name(bin, cmd);
            let plan = usage_positionals(h, bin, cmd).ok_or("usage".to_string()).and_then(|pos| if required_options(h).is_empty() { plan_args(&pos, h, &bank) } else { Err("required".into()) });
            let plan = match plan {
                Ok(p) => p,
                Err(e) => {
                    println!("{c}: FAIL {e}");
                    continue;
                }
            };
            if env("CFIX_MODE") == "plan" {
                std::fs::write(out.join(format!("{name}.run.sh")), run_script(bin, cmd, &plan, true)).unwrap();
                println!("{c}: planned {:?} extra {:?} defaults {:?}", plan.args, plan.extra, plan.defaults);
                continue;
            }
            let Ok(text) = std::fs::read_to_string(out.join(format!("{name}.out"))) else { continue };
            let run = parse_run(&text);
            if run.code != Some(0) {
                println!("{c}: exit {:?} on {}: {}", run.code, plan.primary().map(|f| f.name.as_str()).unwrap_or("?"), fail_reason(&run));
                continue;
            }
            match run.summary.as_ref().ok_or("no summary".to_string()).and_then(verify_plan) {
                Ok((keys, tie)) => {
                    let dir = out.join("skills").join(&name);
                    std::fs::create_dir_all(dir.join("scripts")).unwrap();
                    std::fs::create_dir_all(dir.join("assets")).unwrap();
                    let preview = run.summary.as_ref().and_then(|s| s.get("preview")).and_then(Value::as_str).unwrap_or("");
                    std::fs::write(dir.join("SKILL.md"), skill_md(&name, c, bin, cmd, "", &plan, h, &keys, preview, true)).unwrap();
                    std::fs::write(dir.join("scripts/run.sh"), run_sh(bin, cmd, &plan, true)).unwrap();
                    std::fs::write(dir.join("scripts/verify.sh"), verify_sh(&plan, &keys, &tie)).unwrap();
                    for f in plan.bank_files() {
                        std::fs::copy(bank.dir.join(&f), dir.join("assets").join(&f)).unwrap();
                    }
                    println!("{c}: WROTE {name} (tie {tie}, {} keys)", keys.len());
                }
                Err(e) => println!("{c}: {e}"),
            }
        }
    }

    #[test]
    fn descriptions_are_checked() {
        let items = vec![("rea-scan".to_string(), "rea scan".to_string(), String::new())];
        let ok = parse_descriptions("```json\n{\"rea-scan\":\"Scans a file. Use when you want rea scan output.\"}\n```", &items);
        assert_eq!(ok.len(), 1);
        assert!(parse_descriptions("{\"rea-scan\":\"No trigger words\"}", &items).is_empty());
    }
}
