//! NEEDS VERIFY: a skill's model-written `skillbridge-needs:` claim ("a GPU",
//! "network for downloads", "a model cached or reachable over the network")
//! is checked against what THIS box actually provides, instead of being
//! trusted. Generic: no cartridge is named here.
//!
//! What the box provides (`BoxGear`) comes from the run config and the box
//! recipe only: the network allowlist (`net_allow` / `mine_network`), a GPU
//! device node on the host, models in the Quick Load cache, the secrets the
//! recipe AND the run config declare (and the host holds), a pseudo-terminal
//! for proof runs (`pty`), and the run config's own `unreachable` words.
//!
//! `classify` says, for one claim:
//! - `Reference`: pure documentation (`skillbridge-needs: reference`);
//! - `Keep`: the box definitely can't satisfy it (a hard CUDA requirement
//!   with no GPU, a device or OS the host lacks, a write credential nobody
//!   declared, a host off the allowlist, a word the run config lists as
//!   unreachable, or a need it can't recognise at all): stays `needs`
//!   without running;
//! - `Prove`: the box plausibly provides it (or the gear is only
//!   "recommended"): the skill goes back to P2 to be proved by a real run.
//!   A run that then fails for lack of that gear (`gear_lack`) is marked
//!   `needs` with that evidence; any other failure is an ordinary fail.
//!
//! It changes no skill content and decides nothing about what is mined.

use std::path::Path;

/// The verify-owned metadata line recording the last decision.
pub const CHECK_KEY: &str = "skillbridge-needs-check";

/// What this box provides, as far as needs claims go.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BoxGear {
    pub gpu: bool,
    pub gpu_evidence: String,
    /// The box keeps its network.
    pub net: bool,
    /// The recorded allowlist (empty with `net`: any host).
    pub net_hosts: Vec<String>,
    /// Secrets the box receives: declared by the recipe and the run config,
    /// and present on the host (names only, never values).
    pub secrets: Vec<String>,
    /// Provider keys the run config lets a mining box have.
    pub keys: Vec<String>,
    /// Proof runs can use a pseudo-terminal.
    pub tty: bool,
    /// Models in the box's Quick Load cache.
    pub cached_models: usize,
    /// Where a proof may publish (run config `publish_to`); None: nowhere.
    pub publish_to: Option<String>,
    /// The run config's own unreachable words (lower case).
    pub unreachable: Vec<String>,
    /// Generic host classes the host meets now (android-device, macos, ...).
    pub reachable_classes: Vec<String>,
}

impl BoxGear {
    /// One line for the logs: what the box has.
    pub fn summary(&self) -> String {
        let mut v = vec![];
        v.push(if self.gpu { format!("GPU ({})", self.gpu_evidence) } else { "no GPU (CPU only)".into() });
        v.push(if !self.net {
            "no network".into()
        } else if self.net_hosts.is_empty() {
            "network".into()
        } else {
            format!("network to {}", self.net_hosts.join(", "))
        });
        if self.cached_models > 0 {
            v.push(format!("{} cached model(s)", self.cached_models));
        }
        v.push(if self.secrets.is_empty() { "no secrets declared".into() } else { format!("secrets {}", self.secrets.join(", ")) });
        if self.tty {
            v.push("a pseudo-terminal for proofs".into());
        }
        if let Some(p) = &self.publish_to {
            v.push(format!("publish target {p}"));
        }
        v.join("; ")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Reference,
    Prove,
    Keep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub decision: Decision,
    pub reason: String,
    /// The gear classes the claim names (gpu, network, model, tty, token, ...).
    pub classes: Vec<&'static str>,
}

impl Verdict {
    pub fn word(&self) -> &'static str {
        match self.decision {
            Decision::Reference => "reference",
            Decision::Prove => "proving",
            Decision::Keep => "kept needs",
        }
    }
    /// The `skillbridge-needs-check` value.
    pub fn check_line(&self) -> String {
        format!("{}: {}", match self.decision { Decision::Reference => "reference", Decision::Prove => "prove", Decision::Keep => "keep" }, self.reason)
    }
}

/// The log line for one decision.
pub fn log_line(name: &str, claim: &str, g: &BoxGear, v: &Verdict) -> String {
    format!("{name}: needs claim \"{}\": box has {} → {} ({})", clip(claim, 160), g.summary(), v.word(), v.reason)
}

fn clip(s: &str, n: usize) -> String {
    let s = s.trim().replace('\n', " ");
    if s.chars().count() <= n {
        s
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

fn any(n: &str, words: &[&str]) -> Option<String> {
    words.iter().find(|w| n.contains(*w)).map(|w| w.to_string())
}

/// Host names a claim spells out (`example.org`, `cdn.example.co`).
pub fn hosts_in(note: &str) -> Vec<String> {
    let mut v = vec![];
    for raw in note.split(|c: char| c.is_whitespace() || "(),;'\"`<>".contains(c)) {
        let w = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric()).to_lowercase();
        let w = w.split('/').next().unwrap_or("").to_string();
        let parts: Vec<&str> = w.split('.').collect();
        if parts.len() < 2 || parts.iter().any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')) {
            continue;
        }
        let tld = parts[parts.len() - 1];
        // Not a file name or a version: a short alphabetic TLD that isn't a file extension.
        const FILE_EXT: &[&str] = &["py", "sh", "json", "toml", "md", "txt", "log", "yaml", "yml", "js", "ts", "rs", "csv", "jsonl", "bin", "pt", "safetensors", "gguf", "x", "lock", "cfg", "ini", "html"];
        if !(2..=6).contains(&tld.len()) || !tld.chars().all(|c| c.is_ascii_alphabetic()) || FILE_EXT.contains(&tld) {
            continue;
        }
        if !v.contains(&w) {
            v.push(w);
        }
    }
    v
}

fn host_allowed(host: &str, allow: &[String]) -> bool {
    allow.iter().any(|a| {
        let a = a.trim().trim_start_matches("*.").to_lowercase();
        host == a || host.ends_with(&format!(".{a}"))
    })
}

/// Does a declared secret serve a claim that wants a credential? The secret
/// name without its `_TOKEN` / `_API_KEY` / `_KEY` suffix ("HF_TOKEN" -> "hf")
/// must appear in the claim as a word, as the full name, or as the initials
/// of two or three words in a row ("Some Service" -> "ss"). One declared
/// secret also serves a claim that names no service at all.
pub fn secret_serves(note: &str, secret: &str, only_one: bool) -> bool {
    let n = note.to_lowercase();
    let s = secret.to_lowercase();
    if n.contains(&s) {
        return true;
    }
    let stem = ["_api_key", "_api_token", "_access_token", "_token", "_key"].iter().find_map(|x| s.strip_suffix(x)).unwrap_or(&s).replace('_', "");
    if stem.is_empty() {
        return false;
    }
    let words: Vec<String> = n.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect();
    if words.contains(&stem) {
        return true;
    }
    for k in 2..=3 {
        for win in words.windows(k) {
            let ini: String = win.iter().filter_map(|w| w.chars().next()).collect();
            if ini == stem {
                return true;
            }
        }
    }
    // A claim that names no service ("an API token", "a write token"): no
    // Capitalised word in it (all-caps acronyms such as API or CLI don't count).
    let names_one = note.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w.len() > 1 && w.starts_with(|c: char| c.is_ascii_uppercase()) && w.chars().any(|c| c.is_ascii_lowercase()));
    only_one && !names_one
}

/// Classify one claim against the box.
pub fn classify(note: &str, g: &BoxGear) -> Verdict {
    let n = format!(" {} ", note.trim().to_lowercase());
    let mut classes: Vec<&'static str> = vec![];
    let keep = |reason: String, classes: Vec<&'static str>| Verdict { decision: Decision::Keep, reason, classes };
    if n.trim().is_empty() {
        return keep("empty claim".into(), classes);
    }
    if n.trim_start().starts_with("reference") {
        return Verdict { decision: Decision::Reference, reason: "pure reference".into(), classes };
    }
    // 1. The cartridge's own run config says the box never has it.
    if let Some(w) = g.unreachable.iter().find(|w| !w.trim().is_empty() && n.contains(w.as_str())) {
        return keep(format!("the run config lists \"{w}\" as unreachable for this box"), classes);
    }
    // 2. Devices and other OSes the host does not have.
    const HOSTS: &[(&str, &[&str])] = &[
        ("android-device", &["android device", "android phone", " adb"]),
        ("emulator", &["emulator"]),
        ("macos", &["macos", "mac os", "xcode"]),
        ("windows", &["windows", "powershell"]),
        ("licence", &["licensed", "license key", "licence"]),
    ];
    for (class, words) in HOSTS {
        if let Some(w) = any(&n, words) {
            if !g.reachable_classes.iter().any(|c| c == class) {
                return keep(format!("needs {} (\"{}\"), which this host doesn't have", class, w.trim()), vec![class_name(class)]);
            }
        }
    }
    // 2b. Things no mining box has: a display, a nested container/VM, a
    // service someone keeps running, the user's own machine, data or approval.
    const NEVER: &[(&str, &[&str])] = &[
        ("a display", &["desktop session", "desktop app", "gui host", "x11", "wayland", "display set", "window manager", "a display", "headed browser", "with a browser", "screen session"]),
        ("a nested container or VM runtime", &["container/vm", "vm runtime", "container runtime", "virtual machine", "docker", "podman", "flatpak", "via steam", "steam"]),
        ("a service kept running outside the box", &["running server", "server running", "a running ", "an active ", "localhost:", "live database", "client session", "dap client"]),
        ("the user's own machine, data or approval", &["the user's", "user's own", "your own", " my own", "approval", "profile data", "on this machine", "coding agent", "their own"]),
    ];
    for (what, words) in NEVER {
        if let Some(w) = any(&n, words) {
            return keep(format!("needs {what} (\"{}\"), which a mining box never has", w.trim()), vec!["host"]);
        }
    }
    // 2c. Installing software needs the network.
    let install = any(&n, &["installed", "installation", "install ", "npm ci", "pip install", " on path", " in path", "on pythonpath", "harness"]);
    if install.is_some() && !g.net {
        return keep(format!("needs software installed (\"{}\") and the box has no network to install it", install.unwrap_or_default().trim()), vec!["software"]);
    }
    let soft = any(&n, &["recommended", "optional", "for speed", "faster", "for real throughput", "for real ", "preferably", "ideally", "if available", "gpu-capable"]);
    // 3. GPU.
    if any(&n, &[" gpu", "cuda", "vram", "graphics card", "nvidia"]).is_some() {
        classes.push("gpu");
        if !g.gpu {
            const HARD: &[&str] = &["cuda", "bitsandbytes", "bnb_4bit", "bnb-4bit", "4-bit", "4bit", "8-bit", "8bit", "vram", "flash-attn", "flash attention", "nvidia", "multi-gpu", "multiple gpus", "tensor parallel", "fp8"];
            if let Some(h) = any(&n, HARD) {
                // A hard requirement that is itself only "recommended" stays soft.
                if soft.is_none() {
                    return keep(format!("hard GPU requirement (\"{h}\") and the box has no GPU"), classes);
                }
            }
        }
    }
    // 4. Credentials. Publishing also needs a publish target.
    let write_cred = any(&n, &["write token", "write access", "write key", "push access", "account with", " login", "logged in", "credentials", "cli login", "upload token"]);
    let publish = any(&n, &["upload", "publish", "push to", "push the", "hub upload"]);
    let gated_only = n.contains("gated") || n.contains("private repo") || n.contains("if gated");
    let any_token = any(&n, &[" token", "_token", "api key", "api_key", "apikey", "secret"]);
    if write_cred.is_some() || publish.is_some() || any_token.is_some() {
        classes.push("token");
        let only_one = g.secrets.len() == 1;
        let served = g.secrets.iter().find(|s| secret_serves(note, s, only_one)).cloned();
        let soft_token = any_token.is_some() && write_cred.is_none() && publish.is_none() && (gated_only || soft.is_some());
        if !soft_token {
            match &served {
                None => {
                    let what = write_cred.or(publish.clone()).or(any_token).unwrap_or_default();
                    return keep(format!("needs a credential (\"{}\") and the box is handed none for it (declare it in the recipe's secrets and the run config's mine_secrets, and save it on the server)", what.trim()), classes);
                }
                // A write credential only ever writes somewhere remote: it
                // needs the one place a proof may write, like publishing.
                Some(_) if (publish.is_some() || write_cred.is_some()) && g.publish_to.is_none() => {
                    return keep("writes to a remote service, and the run config names no publish target (publish_to) a proof may write to".into(), classes);
                }
                Some(_) => {}
            }
        }
    }
    // 5. Network.
    let net_words = any(&n, &["network", "download", "reachable over", "internet", "online", "over the net", " hub ", "remote"]);
    let hosts = hosts_in(note);
    if net_words.is_some() || !hosts.is_empty() {
        classes.push("network");
        let cached_alt = any(&n, &["cached", "local path", "locally", "offline", "local text files", "local copy"]);
        if !g.net {
            if cached_alt.is_none() || g.cached_models == 0 {
                return keep("needs the network and the box has none".into(), classes);
            }
        } else if !g.net_hosts.is_empty() {
            if let Some(h) = hosts.iter().find(|h| !host_allowed(h, &g.net_hosts)) {
                return keep(format!("names host {h}, which is not on the box's network allowlist"), classes);
            }
        }
    }
    // 6. A terminal.
    if any(&n, &["interactive", " tty", "terminal", "menu", "keyboard"]).is_some() {
        classes.push("tty");
        if !g.tty {
            return keep("needs an interactive terminal and proofs here run without one".into(), classes);
        }
    }
    // 7. Things a proof can make or the box carries.
    if any(&n, &[" model", "dataset", "checkpoint", "python", "venv", "torch", "pip ", "installed", "script", "config", "file", "package", "library", "long-running", "session", "weights", "prompts"]).is_some() {
        classes.push("software");
    }
    if classes.is_empty() {
        return keep("not a need this check recognises, so it isn't overruled".into(), classes);
    }
    // Software or files alone: provable only where the box can fetch and install.
    if classes == ["software"] && !g.net {
        return keep("needs software or files the box can't fetch without network".into(), classes);
    }
    let mut why: Vec<String> = vec![];
    if classes.contains(&"gpu") && !g.gpu {
        why.push(if soft.is_some() { "the GPU is only recommended: a CPU run with the smallest input decides".into() } else { "no hard CUDA need: a CPU run with the smallest model decides".into() });
    } else if classes.contains(&"gpu") {
        why.push("the host has a GPU".into());
    }
    if classes.contains(&"network") {
        why.push(if g.net { "the box keeps its network".into() } else { "models are cached".into() });
    }
    if classes.contains(&"token") {
        why.push(if g.secrets.is_empty() { "the token is only for gated content".into() } else { format!("the box is handed {}", g.secrets.join(", ")) });
    }
    if classes.contains(&"tty") {
        why.push("proofs can run under a pseudo-terminal".into());
    }
    if classes.contains(&"software") && why.is_empty() {
        why.push("what it names is software or files a proof can install or make".into());
    }
    Verdict { decision: Decision::Prove, reason: why.join("; "), classes }
}

fn class_name(c: &str) -> &'static str {
    match c {
        "android-device" => "device",
        "emulator" => "device",
        "macos" => "os",
        "windows" => "os",
        _ => "licence",
    }
}

/// A run that failed because the box lacks gear: (class, evidence line).
/// Only these failures turn a claimed skill's fail into `needs`.
pub fn gear_lack(output: &str) -> Option<(&'static str, String)> {
    const SIGNS: &[(&str, &[&str])] = &[
        ("gpu", &["cuda is not available", "torch not compiled with cuda", "no cuda gpus are available", "found no nvidia driver", "cuda driver version is insufficient", "no cuda-capable device", "requires a gpu", "requires cuda", "bitsandbytes: cuda", "cuda error: no kernel image"]),
        ("token", &["401 client error", "403 client error", "401 unauthorized", "403 forbidden", "invalid user token", "invalid token", "gatedrepoerror", "you must be authenticated", "token is required", "not authorized", "authentication required", "permission denied for repo", "you don't have the rights"]),
        ("network", &["temporary failure in name resolution", "name or service not known", "network is unreachable", "failed to resolve", "newconnectionerror", "connection refused by the fence", "network access denied", "offline mode is enabled", "could not resolve host"]),
        ("tty", &["not a tty", "input is not a terminal", "noconsolescreenbuffererror", "inappropriate ioctl for device"]),
    ];
    for l in output.lines().rev() {
        let low = l.to_lowercase();
        for (class, signs) in SIGNS {
            if signs.iter().any(|s| low.contains(s)) {
                return Some((class, clip(l, 200)));
            }
        }
    }
    None
}

/// Models in a Quick Load cache folder (the common hub cache layout,
/// `.../hub/models--<org>--<name>`), searched a few levels deep.
pub fn cached_models(dir: &Path) -> usize {
    fn walk(d: &Path, depth: usize, n: &mut usize) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() || e.file_type().is_ok_and(|t| t.is_symlink()) {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("models--") {
                *n += 1;
            } else if depth > 0 && !name.starts_with("datasets--") && name != "venv" && name != "node_modules" {
                walk(&p, depth - 1, n);
            }
        }
    }
    let mut n = 0;
    walk(dir, 4, &mut n);
    n
}

/// The box's gear for a cartridge: run config, host detection, the recipe's
/// declared secrets (`recipe_secrets`), the Quick Load cache folder.
pub fn box_gear(cfg: &super::runconfig::RunConfig, recipe_secrets: &[String], cache_files: Option<&Path>) -> BoxGear {
    let reach = super::runconfig::detect(cfg);
    let gpu = reach.iter().find(|r| r.class == "gpu");
    BoxGear {
        gpu: gpu.is_some_and(|r| r.reachable),
        gpu_evidence: gpu.map(|r| r.evidence.clone()).unwrap_or_default(),
        net: cfg.net_declared(),
        net_hosts: if cfg.mine_network { vec![] } else { cfg.net_allow.clone() },
        secrets: box_secrets(cfg, recipe_secrets).into_iter().filter(|s| crate::secrets::host_key(s).is_some()).collect(),
        keys: cfg.mine_keys.clone(),
        tty: true,
        cached_models: cache_files.map(cached_models).unwrap_or(0),
        publish_to: cfg.publish_to.clone().filter(|p| !p.trim().is_empty()),
        unreachable: cfg.unreachable.iter().map(|w| w.to_lowercase()).collect(),
        reachable_classes: reach.iter().filter(|r| r.reachable).map(|r| r.class.clone()).collect(),
    }
}

/// Secrets a mining/verify box may receive: declared by the recipe AND the
/// run config (`mine_secrets`), and passable to a box at all.
pub fn box_secrets(cfg: &super::runconfig::RunConfig, recipe_secrets: &[String]) -> Vec<String> {
    recipe_secrets.iter().filter(|s| cfg.mine_secrets.contains(s) && crate::secrets::BOX_SECRETS.contains(&s.as_str())).cloned().collect()
}

/// The P2 hint for skills sent back to be proved despite their claim.
pub fn prove_hint(g: &BoxGear, gear_hint: Option<&str>) -> String {
    format!(
        "SkillBridge checked this skill's skillbridge-needs claim against this box, and the box plausibly has what it needs ({}), so it must be proved by a real run instead of being marked needs. {}Write scripts/run.sh and scripts/verify.sh that run the real job on the smallest real input this box can handle (a GPU that is only recommended is not needed: run on the CPU with the smallest model), and run verify.sh yourself. If the program needs an interactive terminal (a menu or prompt), add `skillbridge-tty: \"yes\"` to the metadata and put the keystrokes in assets/tty-keys.txt (one chunk per line, printf escapes such as \\e[B for Down and \\r for Enter): SkillBridge runs verify.sh under a pseudo-terminal and types them. Keep the skillbridge-needs line as it is. If the real run fails only because the box truly lacks the gear (CUDA not available, a 401/403 for a token, the network refused), keep that verify.sh: SkillBridge's own verify run sees the failure and marks the skill needs with that evidence. Secrets reach the box only as environment variables: never print, echo or write them. {} Never fake output or weaken the checks.",
        g.summary(),
        gear_hint.map(|h| format!("{} ", h.trim())).unwrap_or_default(),
        match &g.publish_to {
            Some(p) => format!("A proof may write to one remote place only, {p} (private): never create, write to or publish anything else."),
            None => "A proof may not upload, publish or write to any remote service.".into(),
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu_box() -> BoxGear {
        BoxGear {
            gpu: false,
            net: true,
            net_hosts: vec!["models.example.org".into(), "cdn.example.org".into(), "pypi.org".into()],
            tty: true,
            unreachable: vec!["interactive menu".into(), "rocm".into()],
            ..Default::default()
        }
    }

    #[test]
    fn soft_gpu_network_and_tty_claims_are_proved_on_a_cpu_box_with_network() {
        let g = cpu_box();
        for claim in [
            "a GPU and network for model downloads",
            "a GPU (two full models are loaded)",
            "a model and datasets (network); GPU recommended for the run",
            "a model (e.g. tiny-random/foo) cached locally or reachable over the network",
            "an interactive terminal (questionary prompt) plus network and a GPU for evaluation runs",
            "a GPU and a long-running interactive session",
            "a GPU, the model and datasets (cached or over the network), and an existing study checkpoint",
            "network access to models.example.org (API token for gated repos)",
            "scripts/check_v1.py from the migrate wet skill, and python 3.11+ (tomllib)",
        ] {
            let v = classify(claim, &g);
            assert_eq!(v.decision, Decision::Prove, "{claim}: {v:?}");
        }
    }

    #[test]
    fn hard_or_unavailable_claims_stay_needs() {
        let g = cpu_box();
        for (claim, why) in [
            ("a CUDA GPU (with bitsandbytes for bnb_4bit) and the model cached or reachable over the network", "hard GPU"),
            ("an Android device over adb", "android-device"),
            ("a licensed copy of the disassembler", "licence"),
            ("an account with a write token and network", "credential"),
            ("network access to files.other-host.net", "allowlist"),
            ("the interactive menu of the tool", "unreachable"),
            ("an AMD card with ROCm", "unreachable"),
            ("a quantum annealer", "recognises"),
            ("an API key for the paid service", "credential"),
            ("a Linux X11 desktop session (DISPLAY set, xprop, an EWMH window manager) with the application installed", "display"),
            ("a capture folder, and the agent-env CLI with a container/VM runtime to run the bundle", "container"),
            ("a running ChromaDB server (default localhost:8000, HTTP API v2) and the client package", "service"),
            ("the user's installed agent client, and approval before setup writes", "user's own"),
        ] {
            let v = classify(claim, &g);
            assert_eq!(v.decision, Decision::Keep, "{claim}: {v:?}");
            assert!(v.reason.contains(why), "{claim}: {}", v.reason);
        }
        assert_eq!(classify("reference", &g).decision, Decision::Reference);
        // No network: installed software and software-only claims stay needs.
        let mut off = cpu_box();
        off.net = false;
        for claim in ["FreeCAD installed with freecadcmd in PATH, plus the harness", "a source checkout with dev dependencies installed (npm ci)", "lldb Python bindings and a native executable to debug", "audacity installed; interactive terminal for REPL"] {
            assert_eq!(classify(claim, &off).decision, Decision::Keep, "{claim}");
        }
        // With network, a software-only claim is provable.
        assert_eq!(classify("scripts/check_v1.py from the migrate wet skill, and python 3.11+ (tomllib)", &g).decision, Decision::Prove);
        // No network at all: a download claim stays needs, unless models are cached.
        let mut off = cpu_box();
        off.net = false;
        assert_eq!(classify("network to download the model", &off).decision, Decision::Keep);
        assert_eq!(classify("a model cached locally or reachable over the network", &off).decision, Decision::Keep);
        off.cached_models = 2;
        assert_eq!(classify("a model cached locally or reachable over the network", &off).decision, Decision::Prove);
        // A GPU on the host makes even the hard claim provable.
        let mut gpu = cpu_box();
        gpu.gpu = true;
        assert_eq!(classify("a CUDA GPU (with bitsandbytes for bnb_4bit)", &gpu).decision, Decision::Prove);
        // No pty: a terminal claim stays needs.
        let mut notty = cpu_box();
        notty.tty = false;
        assert_eq!(classify("an interactive terminal", &notty).decision, Decision::Keep);
    }

    #[test]
    fn write_token_claims_need_a_declared_present_secret_and_publishing_a_target() {
        let mut g = cpu_box();
        let claim = "a Some Service account with a write token and network";
        assert_eq!(classify(claim, &g).decision, Decision::Keep);
        g.secrets = vec!["SS_TOKEN".into()];
        // Declared and present, but no publish target: still needs.
        assert_eq!(classify(claim, &g).decision, Decision::Keep);
        assert!(classify(claim, &g).reason.contains("publish_to"));
        g.publish_to = Some("me/private-proofs".into());
        assert_eq!(classify(claim, &g).decision, Decision::Prove, "{:?}", classify(claim, &g));
        // A secret for another service doesn't serve it (two declared).
        g.secrets = vec!["OTHER_TOKEN".into(), "THIRD_API_KEY".into()];
        assert_eq!(classify(claim, &g).decision, Decision::Keep);
        assert!(classify(claim, &g).reason.contains("handed none"));
        // Named by its variable.
        g.secrets = vec!["SS_TOKEN".into(), "OTHER_TOKEN".into()];
        assert_eq!(classify("a valid write token (SS_TOKEN or cli login), network", &g).decision, Decision::Prove);
        // Publishing needs a publish target as well.
        let up = "a finished checkpoint to upload with SS_TOKEN";
        assert_eq!(classify(up, &g).decision, Decision::Prove);
        g.publish_to = None;
        assert_eq!(classify(up, &g).decision, Decision::Keep);
        assert!(classify(up, &g).reason.contains("publish_to"));
        // A token only for gated downloads needs neither.
        assert_eq!(classify("network access to models.example.org (SS_TOKEN for gated repos)", &g).decision, Decision::Prove);
    }

    #[test]
    fn secret_matching() {
        assert!(secret_serves("a Hub write token", "HUB_TOKEN", false));
        assert!(secret_serves("needs MY_TOKEN set", "MY_TOKEN", false));
        assert!(secret_serves("an Acme Cloud account with a write token", "AC_TOKEN", false));
        assert!(!secret_serves("an Acme Cloud account with a write token", "ZZ_TOKEN", false));
        assert!(secret_serves("a write token", "ZZ_TOKEN", true));
        assert!(!secret_serves("a write token", "ZZ_TOKEN", false));
    }

    #[test]
    fn hosts_are_read_but_files_and_versions_are_not() {
        assert_eq!(hosts_in("network access to models.example.org (token for gated repos)"), vec!["models.example.org".to_string()]);
        assert!(hosts_in("scripts/check_v1.py and python 3.11+ (config.toml, run.log)").is_empty());
        assert!(host_allowed("cdn.models.example.org", &["models.example.org".into()]));
        assert!(!host_allowed("evil.org", &["models.example.org".into()]));
    }

    #[test]
    fn gear_lack_reads_real_failure_lines() {
        assert_eq!(gear_lack("Traceback...\nAssertionError: Torch not compiled with CUDA enabled").map(|x| x.0), Some("gpu"));
        assert_eq!(gear_lack("requests.exceptions.HTTPError: 403 Client Error: Forbidden for url").map(|x| x.0), Some("token"));
        assert_eq!(gear_lack("socket.gaierror: [Errno -3] Temporary failure in name resolution").map(|x| x.0), Some("network"));
        assert_eq!(gear_lack("Warning: Input is not a terminal (fd=0).").map(|x| x.0), Some("tty"));
        assert_eq!(gear_lack("AssertionError: expected 3 refusals, got 2"), None);
        assert_eq!(gear_lack("FAIL: output missing"), None);
    }

    /// OFFLINE replay (no box, no model, read-only): classify every `needs`
    /// skill of a library copy. SB_NV_ROOT = a copy of the workspaces root
    /// (with .dos/run-config and <slug>/workspace.toml), SB_NV_LIBS = library
    /// dir names (comma list), SB_NV_OUT = report file.
    #[test]
    #[ignore]
    fn needsverify_offline_replay() {
        let root = std::path::PathBuf::from(std::env::var("SB_NV_ROOT").expect("SB_NV_ROOT"));
        let libs = std::env::var("SB_NV_LIBS").unwrap_or_else(|_| ".skill-library".into());
        let mut out = String::new();
        for lib in libs.split(',') {
            let skills = root.join(lib).join("skills");
            let mut rows: Vec<(String, String, String)> = vec![];
            let mut total = 0usize;
            let mut names: Vec<_> = std::fs::read_dir(&skills).unwrap().flatten().map(|e| e.path()).collect();
            names.sort();
            for d in names {
                let Ok(md) = std::fs::read_to_string(d.join("SKILL.md")) else { continue };
                total += 1;
                let f = crate::sandbox::miner::parse_front(&md);
                if crate::sandbox::miner::meta(&f, "skillbridge-verified") != Some("needs") {
                    continue;
                }
                let note = crate::sandbox::miner::meta(&f, "skillbridge-needs").unwrap_or("").to_string();
                let slug = crate::sandbox::miner::meta(&f, "skillbridge-cartridge").unwrap_or("").to_string();
                rows.push((slug, d.file_name().unwrap().to_string_lossy().to_string(), note));
            }
            out.push_str(&format!("=== {lib}: {total} skills, {} needs\n", rows.len()));
            let mut slugs: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
            slugs.sort();
            slugs.dedup();
            for slug in slugs {
                let cfg = super::super::runconfig::load_or_default(&root, &slug);
                let recipe: Vec<String> = std::fs::read_to_string(root.join(&slug).join("workspace.toml"))
                    .ok()
                    .and_then(|t| toml::from_str::<toml::Value>(&t).ok())
                    .and_then(|v| v.get("sandbox")?.get("secrets")?.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()))
                    .unwrap_or_default();
                let mut base = box_gear(&cfg, &recipe, Some(&root.join(".play-cache").join(&slug).join("files")));
                base.secrets.clear();
                let declared = box_secrets(&cfg, &recipe);
                let scen: Vec<(&str, BoxGear)> = vec![
                    ("A today (no token saved, publish_to unset)", base.clone()),
                    ("B token saved, publish_to unset", BoxGear { secrets: declared.clone(), ..base.clone() }),
                    ("C token saved + publish_to set", BoxGear { secrets: declared.clone(), publish_to: Some("<user>/skillbridge-proofs".into()), ..base.clone() }),
                ];
                let mine: Vec<&(String, String, String)> = rows.iter().filter(|r| r.0 == slug).collect();
                out.push_str(&format!("--- cartridge {slug}: {} needs; recipe secrets {:?}, declared for boxes {:?}\n    box: {}\n", mine.len(), recipe, declared, base.summary()));
                for (label, g) in &scen {
                    let mut p = 0;
                    let mut k = 0;
                    let mut r = 0;
                    let mut lines = String::new();
                    for (_, name, note) in &mine {
                        let v = classify(note, g);
                        match v.decision {
                            Decision::Prove => p += 1,
                            Decision::Keep => k += 1,
                            Decision::Reference => r += 1,
                        }
                        lines.push_str(&format!("    {:<10} {name}: \"{note}\" -- {}\n", v.word(), v.reason));
                    }
                    out.push_str(&format!("  [{label}] prove {p} / keep needs {k} / reference {r}\n"));
                    if label.starts_with('A') || mine.len() <= 60 {
                        out.push_str(&lines);
                    }
                }
            }
        }
        match std::env::var("SB_NV_OUT") {
            Ok(p) => std::fs::write(p, &out).unwrap(),
            Err(_) => println!("{out}"),
        }
    }
}
