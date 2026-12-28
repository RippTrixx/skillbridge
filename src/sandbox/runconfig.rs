//! RUN CONFIG: what the engine needs to know about ONE cartridge's box that
//! the engine itself must not hardcode. It lives beside the libraries, never
//! in the cartridge (so it is not copied into the box and never changes the
//! cartridge pin): `<workspaces>/.dos/run-config/<slug>.toml`.
//!
//! - `heavy_words`: words in a never-timed skill that mark its verify as
//!   CPU-heavy (the engine learns it from verify.ms after the first run).
//! - `unreachable`: needs this box can never meet, on top of the engine's
//!   generic host classes (device, other OS, GPU, network, keys, licence).
//! - `reach_policy`: `static` (default: a need on the unreachable list
//!   retires, as before) or `detect` (a need the host can meet NOW, such as
//!   an Android device over adb when one is paired, is not unreachable).
//!   Detection always runs and is reported; only the policy decides.
//! - `flag_profile`: the program's output-flag family (rungs, flags, the
//!   checks that prove them) for the REPLAY flag stage. No profile, no flag
//!   stage (the universal shared-flag sweep needs none).
//! - `gear_hint`: what the gear check tells the model about the Quick Load gear.
//! - Safety (mining and verify boxes): `mine_network` (default false: the box
//!   loses its network once its install step is done), `net_allow` (hosts the
//!   recipe declares it needs; recorded, and the box keeps its network),
//!   `mine_keys` (provider keys the box may get; default none),
//!   `write_ok` (paths a verify may write besides the skill dir, /out, /tmp),
//!   `[[host_service]]` (a host port the box may reach, and nothing else, e.g.
//!   the host's adb server; `reach` names the host class it serves),
//!   `mine_secrets` (host secrets a box may get, only when its recipe's
//!   `[sandbox] secrets` lists them too; default none), `publish_to` (the one
//!   remote place a proof may write to; default none, see `needsverify`).
//! - `verify_timeout_secs`: how long SkillBridge lets one skill's verify.sh
//!   run in this cartridge's box (its `timeout` and the box exec around it).
//!   Unset: the engine default (`miner::VERIFY_SECS`, 100 s), as always.
//!
//! Missing file: every default (generic engine, nothing cartridge-specific),
//! UNLESS the cartridge declares it needs one. Declarations (any of them):
//! - `cartridge.toml` `[cartridge] run_config = "<name>"` (the repo ships it),
//! - `workspace.toml` `[sandbox] run_config = "<name>"` (the box recipe),
//! - `<workspaces>/.dos/run-config-expect.toml` `[expect] <slug> = "<name>"`
//!   (host registry: outside the cartridge pin and outside every library).
//!
//! A declared config is loaded from `<workspaces>/.dos/run-config/<name>.toml`
//! and a missing or unparsable one is an error: the run refuses to start
//! instead of mining with generic defaults (fail loud).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReachPolicy {
    /// A need on the unreachable list retires (the behaviour before detection).
    #[default]
    Static,
    /// A need whose host class is reachable now does not retire.
    Detect,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FlagPart {
    pub id: String,
    /// Flags the command's help must list for this part.
    pub requires: Vec<String>,
    /// A part that must be offered too.
    #[serde(default)]
    pub after: Option<String>,
    /// Flags without a value dropped from the recorded call before a replay.
    #[serde(default)]
    pub drop_bool: Vec<String>,
    /// Flags with a value dropped from the recorded call before a replay.
    #[serde(default)]
    pub drop_val: Vec<String>,
    /// Flags as listed in flags.sh's header.
    #[serde(default)]
    pub listed: Vec<String>,
    /// SKILL.md usage lines (`{u}` = the command's usage, `{id}` = `<bin> <cmd>`).
    #[serde(default)]
    pub usage: Vec<String>,
    #[serde(default)]
    pub notes: Vec<String>,
    /// Usage lines and notes go after the others (and after the spec lines).
    #[serde(default)]
    pub last: bool,
    /// static | r1 | r2 | r3: where its script goes in flags.sh (r2 parts are exclusive).
    pub slot: String,
    pub script: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FlagProfile {
    pub name: String,
    /// Parts per rung of the fix ladder (rung 0 first).
    pub ladder: Vec<Vec<String>>,
    /// Highest rung that still replays the per-command specs.
    #[serde(default = "d_specs_rung")]
    pub specs_max_rung: u8,
    #[serde(default)]
    pub base_drop: Vec<String>,
    pub parts: Vec<FlagPart>,
    /// Runs before the r2/r3/spec scripts.
    #[serde(default)]
    pub need_ok: String,
    /// The per-command spec replay (`@@SPECS@@`).
    #[serde(default)]
    pub spec_script: String,
    /// SKILL.md line per spec (`{u}`, `{flag}`, `{value}`).
    #[serde(default)]
    pub spec_usage: String,
    #[serde(default)]
    pub budget_note: String,
    /// Budget flags besides `budget_prefixes` (a budget is replayed at its smallest value).
    #[serde(default)]
    pub budget_flags: Vec<String>,
    #[serde(default)]
    pub budget_prefixes: Vec<String>,
    /// Regex of the options whose value is an output path (fresh per replay).
    #[serde(default = "d_output_opts")]
    pub output_opts: String,
}

fn d_specs_rung() -> u8 {
    1
}
fn d_output_opts() -> String {
    "^--(output|output-directory|output-root|json-output)$".into()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunConfig {
    #[serde(default)]
    pub heavy_words: Vec<String>,
    #[serde(default)]
    pub unreachable: Vec<String>,
    #[serde(default)]
    pub reach_policy: ReachPolicy,
    #[serde(default)]
    pub flag_profile: Option<FlagProfile>,
    /// Environment the flag stage's call recorder keeps besides PATH and `<BIN>_*`.
    #[serde(default)]
    pub env_keep: Vec<String>,
    #[serde(default)]
    pub gear_hint: Option<String>,
    #[serde(default)]
    pub mine_network: bool,
    #[serde(default)]
    pub net_allow: Vec<String>,
    #[serde(default)]
    pub mine_keys: Vec<String>,
    #[serde(default)]
    pub write_ok: Vec<String>,
    /// Host services the box may reach (and nothing else): see `hostsvc`.
    #[serde(default)]
    pub host_service: Vec<super::hostsvc::HostService>,
    /// Programs the discrimination check stubs (see `discrim`). Empty: what
    /// the cartridge declares (package.json bin, pyproject scripts) plus the
    /// box recipe's `/cartridge/.dos/bin` shims.
    #[serde(default)]
    pub stub_bins: Vec<String>,
    /// The OpenRouter model for this cartridge's runs on the OpenRouter
    /// backend when the run names none (`openrouter_model` in the run's
    /// options wins). Unset: the engine default. Never turns the backend on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openrouter_model: Option<String>,
    /// Host secrets (env var names, e.g. a hub token saved in Settings) a
    /// mining/verify box may receive. A box gets one only when its recipe's
    /// `[sandbox] secrets` ALSO lists it and the host holds it; passed in the
    /// environment, never written into the box, redacted from command output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mine_secrets: Vec<String>,
    /// The one remote place a proof may write to (e.g. a private repo the
    /// user named). Unset: write-credential and publishing needs stay `needs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_to: Option<String>,
    /// Seconds one verify.sh may run (`miner::verify_secs`). Unset: the
    /// engine default; out-of-range values are clamped there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_timeout_secs: Option<u64>,
    /// Write the cartridge package (`miner::package`) after each mine/retest
    /// batch of this cartridge, into the library the batch worked in.
    /// Default false: a package is then only written on demand (`sandbox_package`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_after_batch: bool,
}

impl RunConfig {
    /// The box recipe declares that mining/verify needs the network.
    pub fn net_declared(&self) -> bool {
        self.mine_network || !self.net_allow.is_empty()
    }
}

pub fn path(root: &Path, slug: &str) -> PathBuf {
    root.join(".dos").join("run-config").join(format!("{slug}.toml"))
}

/// The host registry of expected run configs (`[expect] <slug> = "<name>"`).
pub fn expect_path(root: &Path) -> PathBuf {
    root.join(".dos").join("run-config-expect.toml")
}

/// A run config a cartridge declares it needs, and where it says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declared {
    pub name: String,
    pub by: String,
}

fn toml_str_at(file: &Path, table: &str, key: &str) -> Option<String> {
    let t = std::fs::read_to_string(file).ok()?;
    let v: toml::Value = toml::from_str(&t).ok()?;
    v.get(table)?.get(key)?.as_str().map(|s| s.trim().to_string())
}

/// The run config `slug` declares (cartridge.toml, then its box recipe in
/// workspace.toml, then the host registry). None: it declares none.
pub fn declared(root: &Path, slug: &str) -> Option<Declared> {
    let ws = root.join(slug);
    let tries = [
        (ws.join("cartridge.toml"), "cartridge", "run_config"),
        (ws.join("workspace.toml"), "sandbox", "run_config"),
        (expect_path(root), "expect", slug),
    ];
    tries.into_iter().find_map(|(f, t, k)| toml_str_at(&f, t, k).map(|name| Declared { name, by: format!("{} [{t}] {k}", f.display()) }))
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 64 && !n.starts_with('.') && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Where `slug`'s run config is read from (its declared name, else the slug).
pub fn config_path(root: &Path, slug: &str) -> PathBuf {
    match declared(root, slug) {
        Some(d) if valid_name(&d.name) => path(root, &d.name),
        _ => path(root, slug),
    }
}

/// The run config of `slug`. Defaults only when the cartridge declares
/// none and there is no file. A declared config that is missing, a file
/// that doesn't parse, or a bad declared name is an error: the engine never
/// silently runs a cartridge that needs its config with generic defaults.
pub fn load(root: &Path, slug: &str) -> Result<RunConfig, String> {
    let d = declared(root, slug);
    if let Some(d) = &d {
        if !valid_name(&d.name) {
            return Err(format!("RUN CONFIG: {} declares run_config = {:?}, which is not a valid name (letters, digits, - _ .)", d.by, d.name));
        }
    }
    let p = match &d {
        Some(d) => path(root, &d.name),
        None => path(root, slug),
    };
    match std::fs::read_to_string(&p) {
        Ok(t) => toml::from_str(&t).map_err(|e| format!("RUN CONFIG UNPARSABLE: {}: {e}; refusing to run {slug} with generic defaults", p.display())),
        Err(e) => match d {
            Some(d) => Err(format!("RUN CONFIG MISSING: {} declares run_config = \"{}\" but {} can't be read ({e}); refusing to run {slug} with generic defaults", d.by, d.name, p.display())),
            None => Ok(RunConfig::default()),
        },
    }
}

/// `load` for callers that can't stop: a broken file is logged loudly and
/// the defaults are used.
pub fn load_or_default(root: &Path, slug: &str) -> RunConfig {
    load(root, slug).unwrap_or_else(|e| {
        eprintln!("RUN CONFIG BROKEN, defaults used: {e}");
        RunConfig::default()
    })
}

static ROOT: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// The workspaces root this process mines in (set when a Miner job starts).
pub fn set_root(root: &Path) {
    if let Ok(mut r) = ROOT.lock() {
        *r = Some(root.to_path_buf());
    }
}

/// The workspaces root set by `set_root`.
pub fn root() -> Option<PathBuf> {
    ROOT.lock().ok().and_then(|r| r.clone())
}

/// The run config of `slug` under the root set by `set_root` (defaults before).
pub fn current(slug: &str) -> RunConfig {
    match ROOT.lock().ok().and_then(|r| r.clone()) {
        Some(r) => load_or_default(&r, slug),
        None => RunConfig::default(),
    }
}

// ------------------------------------------------------------------ reachability (generic host classes)

/// Generic host classes no ordinary box has, each with the words a `needs`
/// note uses for it. A class with a probe can become reachable.
pub const HOST_CLASSES: &[(&str, &[&str])] = &[
    ("android-device", &["android device", "adb", "android phone"]),
    ("emulator", &["emulator"]),
    ("macos", &["macos", "mac os", "xcode"]),
    ("windows", &["windows", "powershell"]),
    ("gpu", &["gpu"]),
    ("network", &["network"]),
    ("api-key", &["api key", "api token"]),
    ("licence", &["licensed"]),
];

/// One host class: can this host meet it now, and why.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reach {
    pub class: String,
    pub reachable: bool,
    pub evidence: String,
}

fn adb_devices(out: &str) -> (usize, usize) {
    let mut dev = 0;
    let mut emu = 0;
    for l in out.lines().skip(1) {
        let mut w = l.split_whitespace();
        if let (Some(serial), Some("device")) = (w.next(), w.next()) {
            if serial.starts_with("emulator-") {
                emu += 1;
            } else {
                dev += 1;
            }
        }
    }
    (dev, emu)
}

/// Probe the host (no model, a few ms; `adb devices` when adb is installed).
pub fn detect(cfg: &RunConfig) -> Vec<Reach> {
    let adb = std::process::Command::new("adb").arg("devices").output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).to_string());
    let (dev, emu) = adb.as_deref().map(adb_devices).unwrap_or((0, 0));
    let gpu = ["/dev/nvidia0", "/dev/dri/renderD128", "/dev/kfd"].iter().find(|p| Path::new(p).exists());
    let r = |c: &str, ok: bool, ev: String| Reach { class: c.into(), reachable: ok, evidence: ev };
    vec![
        r("android-device", dev > 0, match &adb { Some(_) => format!("adb: {dev} paired device(s)"), None => "no adb on the host".into() }),
        r("emulator", emu > 0, format!("adb: {emu} emulator(s)")),
        r("macos", cfg!(target_os = "macos"), std::env::consts::OS.into()),
        r("windows", cfg!(target_os = "windows"), std::env::consts::OS.into()),
        r("gpu", gpu.is_some(), gpu.map(|p| p.to_string()).unwrap_or_else(|| "no GPU device node".into())),
        r("network", cfg.net_declared(), if cfg.net_declared() { "the run config declares it".into() } else { "mining boxes have no network".into() }),
        r("api-key", !cfg.mine_keys.is_empty(), if cfg.mine_keys.is_empty() { "no keys declared for mining".into() } else { format!("declared: {}", cfg.mine_keys.join(", ")) }),
        r("licence", false, "never".into()),
    ]
}

/// The need words that make an item unreachable this run: the generic host
/// classes (minus the ones reachable now when the policy is `detect`), plus
/// the run config's own, minus the run's `unreachable_ignore`.
pub fn unreachable_words(cfg: &RunConfig, ignore: &[String], reach: &[Reach]) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    for (class, words) in HOST_CLASSES {
        let ok_now = reach.iter().any(|r| r.class == *class && r.reachable);
        // Detect: a class the host meets now, or one the box recipe serves
        // through a declared host service (its items stay open; they are
        // proved when the device is there), is not unreachable.
        let served = cfg.host_service.iter().any(|h| h.reach.as_deref() == Some(*class));
        if cfg.reach_policy == ReachPolicy::Detect && (ok_now || served) {
            continue;
        }
        v.extend(words.iter().map(|w| w.to_string()));
    }
    v.extend(cfg.unreachable.iter().map(|w| w.to_lowercase()));
    v.retain(|w| !ignore.iter().any(|i| i.trim().to_lowercase() == w.trim()));
    v.dedup();
    v
}

/// A `needs` note names a need on the list.
pub fn unreachable_in(note: &str, words: &[String]) -> bool {
    let n = format!(" {} ", note.to_lowercase());
    words.iter().any(|w| n.contains(w.as_str()))
}

/// One line per class for the logs and reports.
pub fn reach_report(cfg: &RunConfig, reach: &[Reach]) -> String {
    let mut s: Vec<String> = reach.iter().filter(|r| r.reachable).map(|r| format!("{} reachable now ({})", r.class, r.evidence)).collect();
    if s.is_empty() {
        s.push("no host class reachable beyond the box".into());
    }
    format!(
        "{}; retire policy {}{}",
        s.join(", "),
        match cfg.reach_policy {
            ReachPolicy::Static => "static (needs on the list still retire; set reach_policy = \"detect\" in the run config to keep reachable ones)",
            ReachPolicy::Detect => "detect (reachable needs are not retired)",
        },
        {
            let served: Vec<String> = cfg
                .host_service
                .iter()
                .filter_map(|h| {
                    let class = h.reach.as_deref()?;
                    let now = reach.iter().any(|r| r.class == class && r.reachable);
                    Some(format!("; {class} served by host service {} (port {}){}", h.name, h.port, if now { "" } else { ": NOT present now, its items stay open but cannot pass until it is" }))
                })
                .collect();
            served.join("")
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_generic_and_a_broken_file_is_loud() {
        let d = std::env::temp_dir().join(format!("sb-rc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(load(&d, "x").unwrap(), RunConfig::default());
        std::fs::create_dir_all(path(&d, "x").parent().unwrap()).unwrap();
        std::fs::write(path(&d, "x"), "heavy_words = [\"bigtool\"]\nunreachable = [\"licensed gui\"]\nwrite_ok = [\"/root/.bigtool/\"]\n").unwrap();
        let c = load(&d, "x").unwrap();
        assert_eq!(c.heavy_words, vec!["bigtool".to_string()]);
        assert!(!c.net_declared() && c.flag_profile.is_none());
        std::fs::write(path(&d, "x"), "heavy_words = 3").unwrap();
        assert!(load(&d, "x").is_err());
    }

    fn tmp_root(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("sb-rcd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("cart")).unwrap();
        d
    }

    #[test]
    fn a_cartridge_that_declares_no_run_config_gets_defaults() {
        let d = tmp_root("none");
        std::fs::write(d.join("cart/cartridge.toml"), "[cartridge]\nname = \"Cart\"\n").unwrap();
        std::fs::write(d.join("cart/workspace.toml"), "[workspace]\nname = \"Cart\"\n[sandbox]\nimage = \"x\"\n").unwrap();
        assert_eq!(declared(&d, "cart"), None);
        assert_eq!(load(&d, "cart").unwrap(), RunConfig::default());
        assert_eq!(config_path(&d, "cart"), path(&d, "cart"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_declared_run_config_that_is_missing_fails_loud() {
        // cartridge.toml declares it.
        let d = tmp_root("cart");
        std::fs::write(d.join("cart/cartridge.toml"), "[cartridge]\nname = \"Cart\"\nrun_config = \"box-a\"\n").unwrap();
        let e = load(&d, "cart").unwrap_err();
        assert!(e.starts_with("RUN CONFIG MISSING") && e.contains("box-a") && e.contains("cartridge.toml"), "{e}");
        // Present under its declared name (not the slug): loaded.
        std::fs::create_dir_all(path(&d, "x").parent().unwrap()).unwrap();
        std::fs::write(path(&d, "box-a"), "heavy_words = [\"big\"]\n").unwrap();
        assert_eq!(load(&d, "cart").unwrap().heavy_words, vec!["big".to_string()]);
        assert_eq!(config_path(&d, "cart"), path(&d, "box-a"));
        // Unparsable: loud too.
        std::fs::write(path(&d, "box-a"), "heavy_words = 3").unwrap();
        assert!(load(&d, "cart").unwrap_err().starts_with("RUN CONFIG UNPARSABLE"));
        let _ = std::fs::remove_dir_all(&d);

        // The box recipe (workspace.toml [sandbox]) declares it.
        let d = tmp_root("box");
        std::fs::write(d.join("cart/workspace.toml"), "[workspace]\nname = \"Cart\"\n[sandbox]\nrun_config = \"cart\"\n").unwrap();
        let e = load(&d, "cart").unwrap_err();
        assert!(e.starts_with("RUN CONFIG MISSING") && e.contains("[sandbox] run_config"), "{e}");
        let _ = std::fs::remove_dir_all(&d);

        // The host registry expects one (a cartridge whose files say nothing).
        let d = tmp_root("expect");
        std::fs::create_dir_all(d.join(".dos")).unwrap();
        std::fs::write(expect_path(&d), "[expect]\ncart = \"cart\"\nother = \"o\"\n").unwrap();
        assert_eq!(declared(&d, "cart").map(|x| x.name), Some("cart".into()));
        assert!(load(&d, "cart").unwrap_err().starts_with("RUN CONFIG MISSING"));
        assert_eq!(load(&d, "nobody").unwrap(), RunConfig::default(), "only the slugs it names");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_bad_declared_name_is_refused() {
        let d = tmp_root("bad");
        for bad in ["../../etc/passwd", "", ".hidden", "a/b"] {
            std::fs::write(d.join("cart/cartridge.toml"), format!("[cartridge]\nname = \"Cart\"\nrun_config = {bad:?}\n")).unwrap();
            assert!(load(&d, "cart").unwrap_err().contains("not a valid name"), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reachability_is_detected_generically_and_the_policy_decides() {
        assert_eq!(adb_devices("List of devices attached\nR58M123\tdevice\nemulator-5554\tdevice\nX\tunauthorized\n"), (1, 1));
        let reach = vec![Reach { class: "android-device".into(), reachable: true, evidence: "adb: 1".into() }];
        let st = RunConfig::default();
        assert!(unreachable_in("an Android device over adb", &unreachable_words(&st, &[], &reach)), "static: still retires");
        let det = RunConfig { reach_policy: ReachPolicy::Detect, ..Default::default() };
        let w = unreachable_words(&det, &[], &reach);
        assert!(!unreachable_in("an Android device over adb", &w), "detect + paired device: reachable");
        assert!(unreachable_in("a GPU", &w));
        assert!(!unreachable_in("an android device", &unreachable_words(&st, &["android device".into(), "adb".into()], &[])));
        assert!(reach_report(&st, &reach).contains("retire policy static"));
        // A box recipe that serves the class (host service) keeps its items open under detect.
        let served = RunConfig { reach_policy: ReachPolicy::Detect, host_service: vec![super::super::hostsvc::HostService { name: "adb".into(), port: 5037, reach: Some("android-device".into()) }], ..Default::default() };
        assert!(!unreachable_in("an Android device over adb", &unreachable_words(&served, &[], &[])), "served + detect: not retired even before the device is paired");
        assert!(reach_report(&served, &[]).contains("NOT present now"));
    }
}
