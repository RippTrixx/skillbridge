//! The `skillbridge` command line: a local, terminal-only front end to the
//! engine. Everything runs on the user's own machine: mining spawns their
//! local `claude` (Claude Code, headless), boxes run in their local Podman or
//! Docker, and `skillbridge serve` hands proven skills back to their agent
//! over MCP (stdio).

mod badger_px;
pub mod banner;
mod guard;
mod mcp;
mod packages;
mod paths;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::kernel::{EventSink, KernelEvent};
use crate::sandbox::{miner, skillindex};
use crate::studio::{Studio, StudioConfig};

pub use paths::Paths;

const USAGE: &str = "\
usage: skillbridge [--lib <path>] [--home <path>] <command> [args]

commands:
  init                           create an empty library (~/.skillbridge)
  mine <git-url|path>            mine a program into skills with your local
                                 Claude Code, verify each in a sandbox box
  prove [<skill>...|--all]       re-run SkillBridge's own verify on skills
        [--cartridge <slug>]     (no model calls; --fix lets Claude repair)
  search <ask...>                find proven skills for what you want to do
  list [--all]                   skills in the library (--all: unproven too)
  show <skill>                   a skill's SKILL.md, status and files
  package <slug>                 write <lib>/packages/<slug>/ for any agent
  install <path|git-url>         add a SkillBridge package (a folder written
        [--with-cartridge]       by `package`) to the library; --with-cartridge
        [--force]                also fetches the program and its box recipe
  serve                          MCP server on stdio (search / load / run)
  doctor                         check claude, podman/docker, git, library

options:
  --lib <path>     library folder (default ~/.skillbridge/library, or
                   SKILLBRIDGE_LIB, or `library = ...` in config.toml)
  --home <path>    SkillBridge home (default ~/.skillbridge, or SKILLBRIDGE_HOME)
  --json           machine-readable output (search, list, show)
  -h, --help       this help
  -V, --version    version and banner

Connect Claude Code:  claude mcp add skillbridge -- skillbridge serve
";

/// Parsed global options and the rest of the command line.
#[derive(Debug, Default, Clone)]
pub struct Opts {
    pub lib: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub json: bool,
    pub cmd: String,
    pub args: Vec<String>,
}

pub fn parse(argv: &[String]) -> Result<Opts, String> {
    let mut o = Opts::default();
    let mut it = argv.iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--lib" => o.lib = Some(PathBuf::from(it.next().ok_or("--lib needs a path")?)),
            "--home" => o.home = Some(PathBuf::from(it.next().ok_or("--home needs a path")?)),
            "--json" => o.json = true,
            "-h" | "--help" if o.cmd.is_empty() => o.cmd = "help".into(),
            "-V" | "--version" if o.cmd.is_empty() => o.cmd = "version".into(),
            s if s.starts_with("--lib=") => o.lib = Some(PathBuf::from(&s[6..])),
            s if s.starts_with("--home=") => o.home = Some(PathBuf::from(&s[7..])),
            s if o.cmd.is_empty() => o.cmd = s.to_string(),
            s => o.args.push(s.to_string()),
        }
    }
    if o.cmd.is_empty() {
        o.cmd = "help".into();
    }
    Ok(o)
}

/// `skillbridge` entry point; returns the process exit code.
pub fn main() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // The same binary doubles as the simulated MCP server for `builtin` apps.
    if argv.first().map(String::as_str) == Some("--mcp-sim") {
        let profile = argv.get(1).cloned().unwrap_or_else(|| "echo".into());
        if let Err(e) = crate::mcp_bus::sim_server::run(&profile) {
            eprintln!("mcp-sim: {e}");
            return 1;
        }
        return 0;
    }
    let o = match parse(&argv) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("skillbridge: {e}\n\n{USAGE}");
            return 2;
        }
    };
    match o.cmd.as_str() {
        "help" => {
            print!("{USAGE}");
            return 0;
        }
        "version" => {
            match banner::Style::detect() {
                Some(width) => print!("{}", banner::render(width, env!("CARGO_PKG_VERSION"))),
                None => println!("skillbridge {}", env!("CARGO_PKG_VERSION")),
            }
            return 0;
        }
        _ => {}
    }
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("skillbridge: can't start the async runtime: {e}");
            return 1;
        }
    };
    rt.block_on(run(o))
}

fn fail(msg: impl std::fmt::Display) -> i32 {
    eprintln!("skillbridge: {msg}");
    1
}

async fn run(o: Opts) -> i32 {
    let paths = match Paths::resolve(o.home.as_deref(), o.lib.as_deref()) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    match o.cmd.as_str() {
        "init" => cmd_init(&paths, &o.args).await,
        "doctor" => cmd_doctor(&paths).await,
        "install" => cmd_install(&paths, &o.args).await,
        "search" => with_lib(&paths, |root| cmd_search(root, &o)),
        "list" => with_lib(&paths, |root| cmd_list(root, &o)),
        "show" => with_lib(&paths, |root| cmd_show(root, &o)),
        "package" => with_lib(&paths, |root| cmd_package(root, &o.args)),
        "mine" => cmd_mine(&paths, &o.args).await,
        "prove" => cmd_prove(&paths, &o.args).await,
        "serve" => {
            if let Err(e) = paths.activate() {
                return fail(e);
            }
            match mcp::serve(&paths).await {
                Ok(()) => 0,
                Err(e) => fail(e),
            }
        }
        other => {
            eprintln!("skillbridge: unknown command `{other}`\n\n{USAGE}");
            2
        }
    }
}

/// Run an offline library command (no boxes, no model).
fn with_lib(paths: &Paths, f: impl FnOnce(&Path) -> i32) -> i32 {
    if let Err(e) = paths.activate() {
        return fail(e);
    }
    if !paths.library.join("skills").is_dir() {
        return fail(format!("no library at {}: run `skillbridge init` first", paths.library.display()));
    }
    for (name, why) in guard::enforce(&paths.cartridges) {
        eprintln!("note: {name} is unproven now ({why}); `skillbridge prove {name}` re-verifies it");
    }
    f(&paths.cartridges)
}

// ------------------------------------------------------------------ init

async fn cmd_init(paths: &Paths, args: &[String]) -> i32 {
    // `--empty` is accepted for older scripts; every new library is empty.
    if let Some(bad) = args.iter().find(|a| a.as_str() != "--empty") {
        return fail(format!("init: unknown option `{bad}`"));
    }
    match banner::Style::detect() {
        Some(width) => println!("{}", banner::render(width, env!("CARGO_PKG_VERSION"))),
        None => println!("SkillBridge {}: {}\n", env!("CARGO_PKG_VERSION"), banner::TAGLINE),
    }
    let existed = paths.library.join("skills").is_dir();
    if let Err(e) = paths.create() {
        return fail(e);
    }
    if let Err(e) = paths.activate() {
        return fail(e);
    }
    println!("  home      {}", paths.home.display());
    println!("  library   {}{}", paths.library.display(), if existed { " (already there, kept as is)" } else { " (new)" });
    println!("  programs  {}", paths.cartridges.display());
    let n = miner::library(&paths.cartridges).len();
    let proven = miner::library(&paths.cartridges).iter().filter(|k| k.status == "pass").count();
    skillindex::write(&paths.cartridges);
    println!("\n  {n} skill(s) in the library, {proven} proven.");
    println!(
        "\nNext:
  skillbridge doctor                               check claude + podman/docker
  claude mcp add skillbridge -- skillbridge serve  connect your Claude Code
  skillbridge mine <git-url|path>                  mine your first program"
    );
    0
}

// ------------------------------------------------------------------ install

async fn cmd_install(paths: &Paths, args: &[String]) -> i32 {
    let mut name = None;
    let (mut with_cart, mut force) = (false, false);
    for a in args {
        match a.as_str() {
            "--with-cartridge" => with_cart = true,
            "--force" => force = true,
            s if s.starts_with('-') => return fail(format!("install: unknown option `{s}`")),
            s => name = Some(s.to_string()),
        }
    }
    let Some(name) = name else {
        return fail("install: which package? give the path of a package folder (written by `skillbridge package <slug>`) or a git URL");
    };
    if let Err(e) = paths.create().and_then(|_| paths.activate()) {
        return fail(e);
    }
    let pkg = match packages::fetch(paths, &name) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    match packages::install(paths, &pkg, force, with_cart) {
        Ok(r) => {
            println!("{r}");
            skillindex::write(&paths.cartridges);
        }
        Err(e) => return fail(e),
    }
    if with_cart {
        match packages::install_cartridge(paths, &pkg).await {
            Ok(r) => println!("{r}"),
            Err(e) => return fail(e),
        }
    }
    0
}

// ------------------------------------------------------------------ offline commands

fn cmd_search(root: &Path, o: &Opts) -> i32 {
    let mut limit = 10usize;
    let mut words = vec![];
    let mut it = o.args.iter();
    while let Some(a) = it.next() {
        if a == "--limit" {
            limit = it.next().and_then(|n| n.parse().ok()).unwrap_or(limit);
        } else {
            words.push(a.as_str());
        }
    }
    let q = words.join(" ");
    let hits = skillindex::search(root, None, &q, limit);
    if o.json {
        println!("{}", serde_json::to_string_pretty(&hits).unwrap_or_default());
        return 0;
    }
    if hits.is_empty() {
        let total = miner::library(root).len();
        if total == 0 {
            println!("No skills yet: the library is empty. Mine a program with `skillbridge mine <git-url|path>`, or add a package with `skillbridge install <path|git-url>`.");
        } else {
            println!("No proven skill matches \"{q}\" ({total} skill(s) in the library; only proven ones are searched).");
        }
        return 0;
    }
    for h in hits {
        let score = h.score.map(|s| format!("{s:>3}")).unwrap_or_else(|| "  -".into());
        println!("{score}  {}  [{} {}]", h.skill, h.slug, h.kind);
        if let Some(i) = &h.intent {
            println!("      ask: {i}");
        }
        println!("      {}", clip(&h.description, 110));
    }
    0
}

fn cmd_list(root: &Path, o: &Opts) -> i32 {
    let all = o.args.iter().any(|a| a == "--all");
    let mut v = miner::library(root);
    skillindex::annotate(root, &mut v);
    v.sort_by(|a, b| (a.slug.as_str(), a.name.as_str()).cmp(&(b.slug.as_str(), b.name.as_str())));
    let shown: Vec<_> = v.iter().filter(|k| all || k.status == "pass").collect();
    if o.json {
        println!("{}", serde_json::to_string_pretty(&shown).unwrap_or_default());
        return 0;
    }
    let proven = v.iter().filter(|k| k.status == "pass").count();
    println!("{} skill(s), {proven} proven{}", v.len(), if all || proven == v.len() { String::new() } else { format!(" ({} more with --all)", v.len() - proven) });
    for k in shown {
        println!("  {:<10} {:<4} {:<12} {}", status_word(&k.status), k.kind, k.slug, k.name);
    }
    0
}

fn status_word(s: &str) -> &str {
    match s {
        "pass" => "proven",
        "untested" => "unproven",
        "needs" => "needs-gear",
        o => o,
    }
}

fn cmd_show(root: &Path, o: &Opts) -> i32 {
    let Some(name) = o.args.first() else { return fail("show: which skill?") };
    let Some(k) = miner::library(root).into_iter().find(|k| &k.name == name) else {
        return fail(format!("no skill `{name}` in the library"));
    };
    let md = miner::read_skill(root, &k.slug, &k.name).unwrap_or_default();
    let files = miner::skill_files(root, &k.name).unwrap_or_default();
    if o.json {
        println!("{}", serde_json::to_string_pretty(&json!({ "skill": k, "skill_md": md, "files": files })).unwrap_or_default());
        return 0;
    }
    println!("{}  [{} {}, {}]", k.name, k.slug, k.kind, status_word(&k.status));
    if !k.run.is_empty() {
        println!("run: {}", k.run);
    }
    if !k.note.is_empty() {
        println!("note: {}", k.note);
    }
    println!("files: {}", files.iter().map(|f| f.rel.clone()).collect::<Vec<_>>().join(", "));
    println!("\n{md}");
    0
}

fn cmd_package(root: &Path, args: &[String]) -> i32 {
    let Some(slug) = args.first() else { return fail("package: which cartridge slug?") };
    skillindex::write(root);
    match miner::package::write(root, slug, None, crate::cartridge::now_ms()) {
        Ok(s) => {
            println!("packaged {} proven skill(s) of {slug} ({} not packaged) -> {}", s.skills, s.not_packaged, s.dir);
            println!("{} files, {} bytes, manifest sha256 {}", s.files, s.bytes, s.manifest_sha256);
            0
        }
        Err(e) => fail(e),
    }
}

fn clip(s: &str, n: usize) -> String {
    let t = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= n {
        t
    } else {
        format!("{}...", t.chars().take(n).collect::<String>())
    }
}

// ------------------------------------------------------------------ engine

/// The engine, rooted at the user's cartridges folder. Kernel events go to
/// stderr only with SKILLBRIDGE_VERBOSE=1 (stdout stays clean for MCP).
pub(crate) fn studio(paths: &Paths) -> crate::Result<Arc<Studio>> {
    let verbose = std::env::var("SKILLBRIDGE_VERBOSE").is_ok_and(|v| v == "1");
    let sink: EventSink = Arc::new(move |ev: KernelEvent| {
        if verbose {
            if let KernelEvent::Log { text, .. } = ev {
                eprintln!("  . {text}");
            }
        }
    });
    let cfg = StudioConfig {
        workspaces_root: paths.cartridges.clone(),
        builtin_exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("skillbridge")),
        builtin_args: vec!["--mcp-sim".into()],
        pace: Duration::from_millis(0),
    };
    let (s, _sup) = Studio::new(cfg, sink)?;
    Ok(s)
}

/// Boxes run untrusted code: refuse to mine or prove without a container
/// engine unless the user explicitly asked for the unisolated local runtime.
async fn require_isolation(st: &Studio) -> Result<(), String> {
    let info = st.sandbox.info().await;
    if info.isolated || std::env::var("SKILLBRIDGE_SANDBOX").is_ok_and(|v| v == "local") {
        return Ok(());
    }
    Err("no container engine found: install Podman or Docker (see `skillbridge doctor`). \
         SkillBridge runs every mined program and skill inside a throwaway container; \
         SKILLBRIDGE_SANDBOX=local runs them unisolated on this machine (not recommended)."
        .into())
}

/// Follow a Miner job to its end, printing its log; Ctrl-C stops it.
async fn follow() -> i32 {
    let mut seen: Vec<String> = vec![];
    let mut stopping = false;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        let st = miner::MINER.status().await;
        let start = match seen.last() {
            Some(last) => st.log.iter().rposition(|l| l == last).map(|i| i + 1).unwrap_or(0),
            None => 0,
        };
        for l in &st.log[start.min(st.log.len())..] {
            println!("  {l}");
        }
        if !st.log.is_empty() {
            seen = st.log.clone();
        }
        if !st.running {
            let mut ok = true;
            for r in &st.done {
                println!("{}: {}", r.slug, r.note);
                ok &= r.ok;
            }
            if let Some(e) = &st.last_error {
                eprintln!("stopped on an error: {}", e.message);
                ok = false;
            }
            return if ok { 0 } else { 1 };
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
            _ = &mut ctrl_c, if !stopping => {
                eprintln!("\nstopping (finishing the current step; Ctrl-C again to quit at once)...");
                miner::MINER.stop();
                stopping = true;
                tokio::spawn(async { let _ = tokio::signal::ctrl_c().await; std::process::exit(130); });
            }
        }
    }
}

async fn cmd_mine(paths: &Paths, args: &[String]) -> i32 {
    let mut src = None;
    let mut cap = 5usize;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--cap" => cap = it.next().and_then(|n| n.parse().ok()).unwrap_or(cap),
            s if s.starts_with('-') => return fail(format!("mine: unknown option `{s}`")),
            s => src = Some(s.to_string()),
        }
    }
    let Some(src) = src else { return fail("mine: give a git URL or a local folder") };
    if let Err(e) = paths.create().and_then(|_| paths.activate()) {
        return fail(e);
    }
    let st = match studio(paths) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    if let Err(e) = require_isolation(&st).await {
        return fail(e);
    }
    let cs = crate::sandbox::claude_code::status().await;
    if !cs.installed {
        return fail("Claude Code (`claude`) isn't installed: SkillBridge mines with your own Claude Code. See `skillbridge doctor`.");
    }
    if !cs.signed_in && crate::sandbox::openrouter::active().is_none() {
        return fail("Claude Code isn't signed in: run `claude` once and sign in, then try again.");
    }
    let src = match Path::new(&src).canonicalize() {
        Ok(p) if p.is_dir() => p.display().to_string(),
        _ => src,
    };
    println!("importing {src} ...");
    let imp = match st.import_repo_cartridge(&src).await {
        Ok(r) => r,
        Err(e) => return fail(format!("import failed: {e}")),
    };
    for w in &imp.warnings {
        eprintln!("  warning: {w}");
    }
    println!("cartridge `{}`: {}", imp.slug, clip(&imp.summary, 160));
    println!("mining with your local Claude Code; every skill is verified in a {} box ...", st.sandbox.info().await.detail);
    if let Err(e) = miner::MINER.start_with(st.sandbox.clone(), st.manager.clone(), st.kernel.clone(), vec![imp.slug.clone()], cap, None).await {
        return fail(e);
    }
    let code = follow().await;
    let _ = skillindex::write(&paths.cartridges);
    let v = miner::library(&paths.cartridges);
    let mine: Vec<_> = v.iter().filter(|k| k.slug == imp.slug).collect();
    println!("{}: {} skill(s), {} proven. `skillbridge list` / `skillbridge search <ask>`", imp.slug, mine.len(), mine.iter().filter(|k| k.status == "pass").count());
    code
}

async fn cmd_prove(paths: &Paths, args: &[String]) -> i32 {
    let (mut all, mut fix) = (false, false);
    let mut cart: Option<String> = None;
    let mut names: Vec<String> = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--all" => all = true,
            "--fix" => fix = true,
            "--cartridge" => cart = it.next().cloned(),
            s if s.starts_with('-') => return fail(format!("prove: unknown option `{s}`")),
            s => names.push(s.to_string()),
        }
    }
    if let Err(e) = paths.activate() {
        return fail(e);
    }
    for (name, why) in guard::enforce(&paths.cartridges) {
        eprintln!("note: {name} is unproven now ({why})");
    }
    let lib = miner::library(&paths.cartridges);
    if all {
        names = lib.iter().filter(|k| k.status != "quarantined").map(|k| k.name.clone()).collect();
    } else if let Some(c) = &cart {
        names = lib.iter().filter(|k| &k.slug == c && k.status != "quarantined").map(|k| k.name.clone()).collect();
    }
    if names.is_empty() {
        return fail("prove: name skills, or --all, or --cartridge <slug>");
    }
    if let Some(n) = names.iter().find(|n| !lib.iter().any(|k| &k.name == *n)) {
        return fail(format!("no skill `{n}` in the library"));
    }
    let slugs: std::collections::BTreeSet<String> = lib.iter().filter(|k| names.contains(&k.name)).map(|k| k.slug.clone()).collect();
    let st = match studio(paths) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    for s in &slugs {
        if st.manager.load(s).is_err() {
            let hint = if paths.library.join("packages").join(s).join("manifest.json").is_file() {
                ": `skillbridge install <its package> --with-cartridge` fetches it, or mine it again with `skillbridge mine <its repo>`".to_string()
            } else {
                ": mine it again with `skillbridge mine <its repo>`".to_string()
            };
            return fail(format!("the program `{s}` isn't installed here, so its skills can't run{hint}"));
        }
    }
    if let Err(e) = require_isolation(&st).await {
        return fail(e);
    }
    println!("proving {} skill(s) of {} ({})", names.len(), slugs.iter().cloned().collect::<Vec<_>>().join(", "), if fix { "Claude may repair failures" } else { "verify only, no model calls" });
    if let Err(e) = miner::MINER.retest_many(st.sandbox.clone(), st.manager.clone(), st.kernel.clone(), names.clone(), fix, None, None).await {
        return fail(e);
    }
    let code = follow().await;
    let _ = skillindex::write(&paths.cartridges);
    let after = miner::library(&paths.cartridges);
    let proven = after.iter().filter(|k| names.contains(&k.name) && k.status == "pass").count();
    println!("{proven} of {} proven", names.len());
    code
}

// ------------------------------------------------------------------ doctor

async fn cmd_doctor(paths: &Paths) -> i32 {
    let mut bad = 0;
    let mut line = |ok: Option<bool>, what: &str, detail: String| {
        let tag = match ok {
            Some(true) => "ok  ",
            Some(false) => {
                bad += 1;
                "FAIL"
            }
            None => "warn",
        };
        println!("  [{tag}] {what:<16} {detail}");
    };
    println!("skillbridge {} doctor", env!("CARGO_PKG_VERSION"));
    let cs = crate::sandbox::claude_code::status().await;
    match (cs.installed, cs.signed_in) {
        (false, _) => line(Some(false), "claude", "not found: install Claude Code (https://docs.anthropic.com/en/docs/claude-code), then sign in".into()),
        (true, false) => line(Some(false), "claude", format!("{} installed but not signed in: run `claude` and sign in", cs.version)),
        (true, true) => line(Some(true), "claude", format!("{} signed in ({})", cs.version, cs.method)),
    }
    let engines: Vec<(String, Option<String>)> = ["podman", "docker"].iter().map(|b| (b.to_string(), version_of(b))).collect();
    let engine = crate::sandbox::podman_bin();
    let found: Vec<String> = engines.iter().filter_map(|(b, v)| v.as_ref().map(|v| format!("{b} {v}"))).collect();
    if found.is_empty() {
        line(Some(false), "container engine", "neither podman nor docker answers: install one (Podman recommended); boxes need it".into());
    } else {
        line(Some(true), "container engine", format!("{} (using `{engine}`)", found.join(", ")));
        if crate::sandbox::engine_is_docker() && cfg!(target_os = "linux") {
            line(None, "docker", "files a box writes may be owned by root on Linux; rootless Docker or Podman avoids that".into());
        }
    }
    match version_of("git") {
        Some(v) => line(Some(true), "git", v),
        None => line(Some(false), "git", "not found: `mine <git-url>` needs git".into()),
    }
    let lib_ok = paths.library.join("skills").is_dir();
    if lib_ok {
        let _ = paths.activate();
        let v = miner::library(&paths.cartridges);
        line(Some(true), "library", format!("{} ({} skills, {} proven)", paths.library.display(), v.len(), v.iter().filter(|k| k.status == "pass").count()));
    } else {
        line(None, "library", format!("{} not created yet: run `skillbridge init`", paths.library.display()));
    }
    let keys: Vec<&str> = ["ANTHROPIC_API_KEY", "OPENROUTER_API_KEY", "HF_TOKEN"].into_iter().filter(|k| crate::secrets::host_key(k).is_some()).collect();
    line(None, "optional keys", if keys.is_empty() { "none set (not needed: mining uses your Claude Code login)".into() } else { format!("set in the environment: {}", keys.join(", ")) });
    println!();
    if bad == 0 {
        println!("All set. Connect Claude Code with:  claude mcp add skillbridge -- skillbridge serve");
        0
    } else {
        println!("{bad} problem(s) above. Search and serve work without them; mining and proving need claude and a container engine.");
        1
    }
}

fn version_of(bin: &str) -> Option<String> {
    let o = std::process::Command::new(bin).arg("--version").stdin(std::process::Stdio::null()).output().ok()?;
    if !o.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&o.stdout);
    let first = s.lines().next().unwrap_or("").trim().to_string();
    Some(first.split_whitespace().find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit())).map(|w| w.trim_end_matches(',').to_string()).unwrap_or(first))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_globals_anywhere_and_the_command() {
        let o = parse(&s(&["--lib", "/x/lib", "search", "convert", "pdfs", "--json"])).unwrap();
        assert_eq!(o.lib.as_deref(), Some(Path::new("/x/lib")));
        assert_eq!(o.cmd, "search");
        assert_eq!(o.args, s(&["convert", "pdfs"]));
        assert!(o.json);
        assert_eq!(parse(&s(&[])).unwrap().cmd, "help");
        assert_eq!(parse(&s(&["-V"])).unwrap().cmd, "version");
        assert!(parse(&s(&["--lib"])).is_err());
    }
}
