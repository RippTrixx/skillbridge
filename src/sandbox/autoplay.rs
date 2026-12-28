//! Generic Play: work out how to run any cartridge from what is in its
//! folder, with nothing written per program. A cartridge that ships its own
//! `[sandbox]` table keeps it; everything else gets a plan from here.
//!
//! The plan picks a base image from the files it finds, an install step
//! ("setup") that keeps every dependency inside the cartridge copy (so it can
//! be cached between plays), an optional start command the player launches
//! with PRESS START, and the agent guides the co-op AI reads.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use super::{Network, SandboxSpec};

/// Port every auto-played app is asked to serve on (`$PORT`).
pub const APP_PORT: u16 = 7860;

/// What the box found and will do. Sent to the UI with the session.
#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct PlayInfo {
    /// "Node.js · pnpm", "Python", "Rust", "Go", "C / C++", "Docs & skills", "Custom".
    pub kind: String,
    /// Icon hint for the UI: node | python | rust | go | cpp | book | box.
    pub icon: String,
    pub image: String,
    /// The install step, shown on the loading screen.
    pub setup: Option<String>,
    /// none | running | done | failed | cached
    pub setup_status: String,
    /// What PRESS START runs (served on `$PORT`).
    pub start: Option<String>,
    /// True once PRESS START was used.
    pub started: bool,
    /// Agent guides found in the repo (relative paths), best first.
    pub guides: Vec<String>,
    /// Loaded installed dependencies from the save cache.
    pub quick_load: bool,
    /// Short facts for the loading screen ("Found pnpm-lock.yaml").
    pub notes: Vec<String>,
    /// True when the cartridge brought its own `[sandbox]` table.
    pub custom: bool,
}

/// A plan plus the parts that stay on the server.
#[derive(Debug, Clone)]
pub struct Plan {
    pub info: PlayInfo,
    pub spec: SandboxSpec,
    /// Folder names (anywhere in the tree, not nested in each other) that hold
    /// installed dependencies and are kept between plays.
    pub cache_names: Vec<String>,
    /// Files whose contents decide whether the cache is still good.
    pub lock_files: Vec<String>,
}

impl Plan {
    /// Cache key: image + setup + every lock file's bytes.
    pub fn cache_key(&self, dir: &Path) -> String {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.spec.image.hash(&mut h);
        self.spec.setup.hash(&mut h);
        for f in &self.lock_files {
            f.hash(&mut h);
            if let Ok(b) = std::fs::read(dir.join(f)) {
                b.hash(&mut h);
            }
        }
        format!("{:016x}", h.finish())
    }
}

/// Node majors the plan can boot, newest LTS first. The cartridge's own
/// `engines.node` range picks among them; with no range, the newest LTS.
const NODE_MAJORS: &[(u32, &str)] = &[
    (24, "docker.io/library/node:24-bookworm-slim"),
    (22, "docker.io/library/node:22-bookworm-slim"),
    (20, "docker.io/library/node:20-bookworm-slim"),
];

/// Does the newest release of `major` satisfy one npm range part
/// (`^24.22.1`, `>=26`, `<23`, `22.x`, `*`)?
fn node_part_ok(major: u32, part: &str) -> bool {
    let part = part.trim().trim_start_matches('v');
    if part.is_empty() || part == "*" || part.eq_ignore_ascii_case("x") || part == "latest" {
        return true;
    }
    let (op, rest) = ["<=", ">=", "<", ">", "^", "~", "="]
        .iter()
        .find_map(|o| part.strip_prefix(o).map(|r| (*o, r.trim().trim_start_matches('v'))))
        .unwrap_or(("", part));
    let mut nums = rest.split('.');
    let Some(m) = nums.next().and_then(|n| n.parse::<u32>().ok()) else { return op.is_empty() };
    let more = nums.any(|n| n.parse::<u32>().is_ok_and(|v| v > 0));
    match op {
        ">=" => major >= m,
        ">" => major > m || (major == m && more),
        "<" => major < m || (major == m && more),
        "<=" => major <= m,
        _ => major == m,
    }
}

/// The base image for a Node cartridge: the newest LTS its `engines.node` allows.
fn node_image(pkg: &Value) -> &'static str {
    let range = pkg.get("engines").and_then(|e| e.get("node")).and_then(Value::as_str).unwrap_or("").trim();
    if range.is_empty() {
        return NODE_MAJORS[0].1;
    }
    let ok = |major: u32| {
        range.split("||").any(|clause| {
            let clause = clause.trim();
            if let Some((a, b)) = clause.split_once(" - ") {
                return node_part_ok(major, &format!(">={a}")) && node_part_ok(major, &format!("<={b}"));
            }
            clause.split_whitespace().all(|p| node_part_ok(major, p))
        })
    };
    NODE_MAJORS.iter().find(|(m, _)| ok(*m)).map(|(_, i)| *i).unwrap_or(NODE_MAJORS[0].1)
}

const GUIDE_FILES: &[&str] = &[
    "AGENTS.md",
    "CLAUDE.md",
    "AGENT_GUIDE.md",
    "CODEX.md",
    "GEMINI.md",
    ".cursorrules",
    "CONTRIBUTING.md",
    "README.md",
    "readme.md",
    "README.MD",
];

fn exists(dir: &Path, f: &str) -> bool {
    dir.join(f).exists()
}

/// Agent guides, best first: agent docs, then skills and playbooks, then README.
pub fn guides(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    for f in GUIDE_FILES.iter().take(6) {
        if dir.join(f).is_file() {
            v.push((*f).to_string());
        }
    }
    // The repo's own instructions for agents (llms.txt) and a top-level skill
    // folder (e.g. archify/SKILL.md): that is how the program is meant to run.
    if dir.join("llms.txt").is_file() {
        v.push("llms.txt".into());
    }
    if dir.join("SKILL.md").is_file() {
        v.push("SKILL.md".into());
    }
    if let Ok(rd) = std::fs::read_dir(dir) {
        let mut top: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().join("SKILL.md").is_file())
            .map(|e| format!("{}/SKILL.md", e.file_name().to_string_lossy()))
            .collect();
        top.sort();
        v.extend(top.into_iter().take(3));
    }
    for sub in ["skills", ".claude/skills", "playbooks"] {
        let base = dir.join(sub);
        let Ok(rd) = std::fs::read_dir(&base) else { continue };
        let mut found: Vec<String> = vec![];
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                for name in ["SKILL.md", "skill.md", "README.md"] {
                    if p.join(name).is_file() {
                        found.push(format!("{sub}/{}/{name}", e.file_name().to_string_lossy()));
                        break;
                    }
                }
            } else if p.extension().is_some_and(|x| x == "md") && e.file_name() != "readme-manual.md" {
                found.push(format!("{sub}/{}", e.file_name().to_string_lossy()));
            }
        }
        found.sort();
        v.extend(found.into_iter().take(12));
    }
    for f in GUIDE_FILES.iter().skip(6) {
        if dir.join(f).is_file() {
            v.push((*f).to_string());
            break;
        }
    }
    v.dedup();
    v
}

const ENSURE_GIT: &str = "command -v git >/dev/null 2>&1 || { echo 'Adding git to the box'; (mkdir -p /tmp/dos-apt/partial && apt-get -o APT::Sandbox::User=root -o Dir::Cache::Archives=/tmp/dos-apt/ update -qq && apt-get -o APT::Sandbox::User=root -o Dir::Cache::Archives=/tmp/dos-apt/ install -y -qq --no-install-recommends git ca-certificates) >/dev/null 2>&1 || apk add -q --no-cache git >/dev/null 2>&1; }; ";

/// Gear a cartridge installs for itself (an engine, a JDK) declares its
/// variables in /cartridge/.dos/env.sh. It rides the save cache with the rest
/// of .dos, every command sources it, and bash scripts get it via BASH_ENV.
/// Basic tools slim images lack that installs and engines expect (git for
/// git deps and patch steps, ps for process checks). System packages live in
/// the container, not the save cache, so this runs on every boot, Quick Load
/// included; it does nothing when they're already there.
pub const BASE_TOOLS: &str = "need=''; command -v git >/dev/null 2>&1 || need=\"$need git ca-certificates\"; command -v ps >/dev/null 2>&1 || need=\"$need procps\"; [ -z \"$need\" ] || { (mkdir -p /tmp/dos-apt/partial && apt-get -o APT::Sandbox::User=root -o Dir::Cache::Archives=/tmp/dos-apt/ update -qq && apt-get -o APT::Sandbox::User=root -o Dir::Cache::Archives=/tmp/dos-apt/ install -y -qq --no-install-recommends $need) >/dev/null 2>&1 || apk add -q --no-cache $need >/dev/null 2>&1; }; true";

pub const GEAR_ENV: &str = "[ -f /cartridge/.dos/env.sh ] && . /cartridge/.dos/env.sh; ";

fn safe_word(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) && !s.starts_with('.')
}

fn safe_path(s: &str) -> bool {
    !s.is_empty() && !s.contains("..") && !s.starts_with('/') && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
}

fn base_env() -> BTreeMap<String, String> {
    let mut e = BTreeMap::new();
    // Everything a tool installs lands inside the cartridge copy, so the
    // save cache can carry it to the next play.
    e.insert("HOME".into(), "/cartridge/.dos/home".into());
    e.insert("XDG_CACHE_HOME".into(), "/cartridge/.dos/cache".into());
    e.insert("npm_config_cache".into(), "/cartridge/.dos/npm".into());
    e.insert("PIP_CACHE_DIR".into(), "/cartridge/.dos/pip".into());
    e.insert("CARGO_HOME".into(), "/cartridge/.dos/cargo".into());
    e.insert("GOPATH".into(), "/cartridge/.dos/go".into());
    e.insert("GOCACHE".into(), "/cartridge/.dos/go-build".into());
    e.insert("COREPACK_HOME".into(), "/cartridge/.dos/corepack".into());
    e.insert("BUN_INSTALL".into(), "/cartridge/.dos/bun".into());
    e.insert(
        "PATH".into(),
        "/cartridge/.venv/bin:/cartridge/node_modules/.bin:/cartridge/.dos/bun/bin:/cartridge/.dos/cargo/bin:/cartridge/.dos/go/bin:/cartridge/.dos/bin:/usr/local/cargo/bin:/usr/local/go/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
    );
    e.insert("BASH_ENV".into(), "/cartridge/.dos/env.sh".into());
    e.insert("HOST".into(), "0.0.0.0".into());
    e.insert("PYTHONUNBUFFERED".into(), "1".into());
    e.insert("CI".into(), "1".into());
    e
}

/// Build the plan for a cartridge folder.
pub fn plan(dir: &Path, own: Option<&SandboxSpec>) -> Plan {
    let guides = guides(dir);
    if let Some(s) = own {
        let info = PlayInfo {
            kind: "Custom".into(),
            icon: "box".into(),
            image: s.image.clone(),
            setup: s.setup.clone(),
            setup_status: if s.setup.is_some() { "running".into() } else { "none".into() },
            start: None,
            started: s.command.is_some(),
            guides,
            quick_load: false,
            notes: vec!["This cartridge brings its own box settings".into()],
            custom: true,
        };
        return Plan { info, spec: s.clone(), cache_names: vec![".dos".into()], lock_files: vec![] };
    }

    let mut notes: Vec<String> = vec![];
    let mut lock_files: Vec<String> = vec![];
    let mut cache_names: Vec<String> = vec![".dos".into()];
    let (kind, icon, image, setup, start): (String, &str, &str, Option<String>, Option<String>);

    if exists(dir, "package.json") {
        let pkg: Value = std::fs::read_to_string(dir.join("package.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        let (pm, install) = if exists(dir, "pnpm-lock.yaml") {
            ("pnpm", "corepack enable --install-directory .dos/bin && pnpm install")
        } else if exists(dir, "bun.lock") || exists(dir, "bun.lockb") {
            ("bun", "npm install -g bun --prefix .dos && bun install")
        } else if exists(dir, "yarn.lock") {
            ("yarn", "corepack enable --install-directory .dos/bin && yarn install")
        } else {
            ("npm", "npm install --no-audit --no-fund")
        };
        for f in ["package.json", "package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lock", "bun.lockb"] {
            if exists(dir, f) {
                lock_files.push(f.into());
            }
        }
        notes.push(format!("Found package.json · using {pm}"));
        let mono = pkg.get("workspaces").is_some() || exists(dir, "pnpm-workspace.yaml");
        if mono {
            notes.push("Monorepo: install may take a few minutes the first time".into());
        }
        let scripts = pkg.get("scripts").and_then(Value::as_object);
        let has = |s: &str| scripts.is_some_and(|m| m.contains_key(s));
        let run = |s: &str| if pm == "npm" { format!("npm run {s}") } else { format!("{pm} run {s}") };
        start = ["dev", "start", "preview", "serve"].iter().find(|s| has(s)).map(|s| {
            // A monorepo's dev server usually needs its packages built first.
            if mono && has("build") && *s == "dev" {
                format!("{} && {}", run("build"), run(s))
            } else {
                run(s)
            }
        });
        cache_names.push("node_modules".into());
        // A package that ships a CLI (`bin`) gets it on PATH, so skills and
        // their verify scripts can call it by name. Compile first if the repo
        // has a compile step (a full build can be far heavier).
        let mut bins: Vec<(String, String)> = vec![];
        match pkg.get("bin") {
            Some(Value::String(path)) => {
                let name = pkg.get("name").and_then(Value::as_str).unwrap_or("app");
                bins.push((name.rsplit('/').next().unwrap_or(name).to_string(), path.clone()));
            }
            Some(Value::Object(m)) => {
                for (k, v) in m {
                    if let Some(path) = v.as_str() {
                        bins.push((k.clone(), path.to_string()));
                    }
                }
            }
            _ => {}
        }
        bins.retain(|(n, p)| safe_word(n) && safe_path(p));
        let mut install = install.to_string();
        if !bins.is_empty() {
            if has("compile") {
                install.push_str(&format!(" && {}", run("compile")));
                // Quick Load skips setup, so the compiled output rides the cache.
                cache_names.push("dist".into());
            }
            install.push_str(" && mkdir -p .dos/bin");
            for (n, p) in &bins {
                install.push_str(&format!(
                    " && printf '#!/bin/sh\\nexec node /cartridge/{p} \"$@\"\\n' > .dos/bin/{n} && chmod +x .dos/bin/{n}"
                ));
            }
            let names: Vec<&str> = bins.iter().map(|(n, _)| n.as_str()).collect();
            notes.push(format!("Puts its CLI on PATH: {}", names.join(", ")));
        }
        kind = format!("Node.js · {pm}");
        icon = "node";
        image = node_image(&pkg);
        setup = Some(install);
    } else if exists(dir, "Cargo.toml") {
        lock_files.extend(["Cargo.toml", "Cargo.lock"].iter().filter(|f| exists(dir, f)).map(|f| f.to_string()));
        notes.push("Found Cargo.toml".into());
        cache_names.push("target".into());
        kind = "Rust".into();
        icon = "rust";
        image = "docker.io/library/rust:1-slim-bookworm";
        setup = Some("cargo fetch".into());
        start = std::fs::read_to_string(dir.join("Cargo.toml"))
            .ok()
            .filter(|t| t.contains("[[bin]]") || dir.join("src/main.rs").is_file())
            .map(|_| "cargo run --release".into());
    } else if exists(dir, "go.mod") {
        lock_files.extend(["go.mod", "go.sum"].iter().filter(|f| exists(dir, f)).map(|f| f.to_string()));
        notes.push("Found go.mod".into());
        kind = "Go".into();
        icon = "go";
        image = "docker.io/library/golang:1.23-bookworm";
        setup = Some("go mod download".into());
        start = exists(dir, "main.go").then(|| "go run .".into());
    } else if ["requirements.txt", "pyproject.toml", "setup.py", "Pipfile"].iter().any(|f| exists(dir, f)) {
        let venv = "python3 -m venv .venv";
        let install = if exists(dir, "requirements.txt") {
            notes.push("Found requirements.txt".into());
            format!("{venv} && .venv/bin/pip install -r requirements.txt")
        } else {
            notes.push("Found a Python package".into());
            format!("{venv} && .venv/bin/pip install -e .")
        };
        lock_files.extend(
            ["requirements.txt", "pyproject.toml", "setup.py", "setup.cfg", "Pipfile.lock"].iter().filter(|f| exists(dir, f)).map(|f| f.to_string()),
        );
        cache_names.push(".venv".into());
        kind = "Python".into();
        icon = "python";
        image = "docker.io/library/python:3.12-slim";
        setup = Some(install);
        start = ["app.py", "main.py", "server.py", "webui.py", "demo.py"]
            .iter()
            .find(|f| exists(dir, f))
            .map(|f| format!("python3 {f}"));
    } else if ["CMakeLists.txt", "Makefile", "SConstruct", "meson.build"].iter().any(|f| exists(dir, f)) {
        notes.push("Found a C / C++ build".into());
        kind = "C / C++".into();
        icon = "cpp";
        image = "docker.io/library/gcc:14-bookworm";
        setup = None;
        start = None;
    } else {
        notes.push("No build files: docs, prompts and skills".into());
        kind = "Docs & skills".into();
        icon = "book";
        image = "docker.io/library/python:3.12-slim";
        setup = None;
        start = None;
    }
    if !guides.is_empty() {
        notes.push(format!("{} guide(s) for the AI", guides.len()));
    }

    // Slim images have no git, yet many installs need it (git dependencies,
    // `prepare` scripts that apply patches). Add it once, before the install.
    // The box drops every capability, so apt can't switch to its own _apt user.
    let setup = setup.map(|s| format!("{ENSURE_GIT}{s}"));
    let spec = SandboxSpec {
        image: image.into(),
        command: None,
        app_port: Some(APP_PORT),
        cpus: 2.0,
        memory_mb: 6144,
        network: Network::Open,
        ttl_minutes: 60,
        keys: vec![],
        setup: setup.clone(),
        env: base_env(),
        run_config: None,
        gpu: None,
        secrets: vec![],
    };
    let info = PlayInfo {
        kind,
        icon: icon.into(),
        image: image.into(),
        setup_status: if setup.is_some() { "running".into() } else { "none".into() },
        setup,
        start,
        started: false,
        guides,
        quick_load: false,
        notes,
        custom: false,
    };
    Plan { info, spec, cache_names, lock_files }
}

/// Dependency folders in a tree: any folder named in `names`, found up to a
/// few levels deep, never looking inside one already found.
pub fn find_cache_dirs(root: &Path, names: &[String]) -> Vec<String> {
    fn go(root: &Path, dir: &Path, names: &[String], depth: usize, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if !ft.is_dir() || ft.is_symlink() {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            let p = e.path();
            if names.contains(&name) {
                out.push(p.strip_prefix(root).unwrap_or(&p).display().to_string());
            } else if depth < 4 && name != ".git" {
                go(root, &p, names, depth + 1, out);
            }
        }
    }
    let mut v = vec![];
    go(root, root, names, 0, &mut v);
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dos-autoplay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn detects_node_with_lockfile_and_scripts() {
        let d = tmp("node");
        std::fs::write(d.join("package.json"), r#"{"scripts":{"build":"x","dev":"vite"}}"#).unwrap();
        std::fs::write(d.join("pnpm-workspace.yaml"), "packages: []").unwrap();
        std::fs::write(d.join("pnpm-lock.yaml"), "lock").unwrap();
        std::fs::write(d.join("AGENTS.md"), "# guide").unwrap();
        std::fs::create_dir_all(d.join("skills/cut")).unwrap();
        std::fs::write(d.join("skills/cut/SKILL.md"), "x").unwrap();
        let p = plan(&d, None);
        assert_eq!(p.info.kind, "Node.js · pnpm");
        assert_eq!(p.info.start.as_deref(), Some("pnpm run build && pnpm run dev"), "monorepo builds first");
        assert!(p.spec.setup.as_deref().unwrap().contains("pnpm install"));
        assert_eq!(p.info.guides, vec!["AGENTS.md".to_string(), "skills/cut/SKILL.md".to_string()]);
        assert_eq!(p.spec.network, Network::Open);
        assert!(p.spec.validate().is_ok());
        let k1 = p.cache_key(&d);
        std::fs::write(d.join("pnpm-lock.yaml"), "lock2").unwrap();
        assert_ne!(k1, p.cache_key(&d), "a new lockfile invalidates the cache");
    }

    #[test]
    fn node_cli_goes_on_path_and_git_is_ensured() {
        let d = tmp("nodebin");
        std::fs::write(d.join("package.json"), r#"{"name":"rea-agents","bin":{"rea":"scripts/rea.mjs","bad;rm":"x.js","up":"../x"},"scripts":{"compile":"tsc","prepare":"node p.mjs"}}"#).unwrap();
        let p = plan(&d, None);
        let s = p.spec.setup.as_deref().unwrap();
        assert!(s.starts_with("command -v git"), "git first: {s}");
        assert!(s.contains("npm install --no-audit --no-fund && npm run compile"));
        assert!(s.contains("exec node /cartridge/scripts/rea.mjs \"$@\""));
        assert!(s.contains("> .dos/bin/rea && chmod +x .dos/bin/rea"));
        assert!(!s.contains("bad;rm") && !s.contains("../x"), "unsafe bins dropped");
        assert!(p.cache_names.contains(&"dist".to_string()), "compiled output is cached");
        assert!(p.spec.validate().is_ok());
    }

    #[test]
    fn detects_python_rust_go_and_docs() {
        let d = tmp("py");
        std::fs::write(d.join("requirements.txt"), "requests").unwrap();
        std::fs::write(d.join("app.py"), "").unwrap();
        let p = plan(&d, None);
        assert_eq!(p.info.kind, "Python");
        assert_eq!(p.info.start.as_deref(), Some("python3 app.py"));
        assert!(p.cache_names.contains(&".venv".to_string()));

        let d = tmp("rs");
        std::fs::write(d.join("Cargo.toml"), "[package]\nname='x'").unwrap();
        assert_eq!(plan(&d, None).info.kind, "Rust");
        assert_eq!(plan(&d, None).info.start, None, "a library has nothing to start");

        let d = tmp("go");
        std::fs::write(d.join("go.mod"), "module x").unwrap();
        std::fs::write(d.join("main.go"), "").unwrap();
        assert_eq!(plan(&d, None).info.start.as_deref(), Some("go run ."));

        let d = tmp("docs");
        std::fs::write(d.join("README.md"), "# hi").unwrap();
        let p = plan(&d, None);
        assert_eq!(p.info.kind, "Docs & skills");
        assert_eq!(p.spec.setup, None);
        assert_eq!(p.info.guides, vec!["README.md".to_string()]);
    }

    #[test]
    fn own_sandbox_table_wins() {
        let d = tmp("own");
        std::fs::write(d.join("package.json"), "{}").unwrap();
        let own = SandboxSpec { command: Some("python3 x.py".into()), ..Default::default() };
        let p = plan(&d, Some(&own));
        assert!(p.info.custom);
        assert_eq!(p.spec.command.as_deref(), Some("python3 x.py"));
    }

    #[test]
    fn finds_nested_dependency_folders_once() {
        let d = tmp("nm");
        for p in ["node_modules/a/node_modules", "packages/x/node_modules", ".dos/npm"] {
            std::fs::create_dir_all(d.join(p)).unwrap();
        }
        let v = find_cache_dirs(&d, &["node_modules".into(), ".dos".into()]);
        assert_eq!(v, vec![".dos", "node_modules", "packages/x/node_modules"]);
    }

    #[test]
    fn node_image_follows_engines() {
        let img = |r: &str| node_image(&serde_json::json!({"engines":{"node":r}}));
        assert_eq!(img("^22.23.4 || ^24.22.1 || >=26.12.1"), "docker.io/library/node:24-bookworm-slim");
        assert_eq!(img(">=18 <23"), "docker.io/library/node:22-bookworm-slim");
        assert_eq!(img("20.x"), "docker.io/library/node:20-bookworm-slim");
        assert_eq!(img(">=20"), "docker.io/library/node:24-bookworm-slim");
        assert_eq!(img("18 - 22"), "docker.io/library/node:22-bookworm-slim");
        assert_eq!(node_image(&serde_json::json!({})), "docker.io/library/node:24-bookworm-slim");
    }
}
