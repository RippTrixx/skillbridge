//! Temporary sandbox sessions: "insert" a cartridge into a fresh, throwaway
//! box, use the program live, then eject. Ejecting keeps what the cartridge
//! wrote to `/out` (copied into the cartridge's save data) and wipes the rest.
//!
//! Two runtimes:
//! * `podman` — a real container per session (rootless Podman): CPU / memory
//!   / pid caps, all capabilities dropped, no-new-privileges, network off or
//!   on per the cartridge, only `/cartridge` (a copy) and `/out` mounted.
//! * `local`  — no isolation. The program runs as a normal process inside a
//!   scratch copy of the cartridge. Used when Podman is missing (dev
//!   machines, tests); the UI labels it "not isolated".
//!
//! Every cartridge can be played. One with a `[sandbox]` table in
//! workspace.toml uses it; any other gets a generic plan from `autoplay`
//! (runtime picked from its files, dependencies installed in the box and
//! cached between plays).

pub mod autoplay;
pub mod claude_code;
pub mod openrouter;
pub mod miner;
pub mod coverage;
pub mod probe;
pub mod coop;
pub mod gateway;
pub mod taskroute;
pub mod compile;
pub mod boxtool;
pub mod helpers;
pub mod skillindex;
pub mod safety;
pub mod runconfig;
pub mod hostsvc;
pub mod discrim;
pub mod gpupod;
pub mod pty;
pub mod needsverify;
pub mod legacy;
pub mod spendcap;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::kernel::{now_ms, EventSink, KernelEvent};
use crate::workspace::{copy_dir, WorkspaceManager};
use crate::{Error, Result};

pub const MAX_OUTPUT: usize = 64 * 1024;
/// One terminal / co-op command may run this long.
pub const EXEC_TIMEOUT_SECS: u64 = 120;
/// The install step may run this long.
pub const SETUP_TIMEOUT_SECS: u64 = 20 * 60;
pub const MAX_TTL_MINUTES: u32 = 240;
/// A job box whose owner died while it was still booting is reaped once it
/// is this old (podman run + install can take up to 30 min between them).
pub const ORPHAN_BOOT_GRACE_MS: i64 = 30 * 60_000;

// ------------------------------------------------------------------ spec

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    /// No network at all (the default).
    #[default]
    None,
    /// Normal outbound internet.
    Open,
}

fn d_image() -> String {
    "docker.io/library/python:3.12-slim".into()
}
fn d_cpus() -> f32 {
    2.0
}
fn d_mem() -> u32 {
    4096
}
fn d_ttl() -> u32 {
    30
}

/// `[sandbox]` in workspace.toml.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SandboxSpec {
    /// Container image the program runs in.
    #[serde(default = "d_image")]
    pub image: String,
    /// Shell command started inside the box (cwd = the cartridge copy).
    /// `$PORT` is the port to serve on, `$OUT_DIR` is where results go and
    /// `$DOS_BASE_PATH` is the URL prefix the app is served under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Port the program serves its UI on inside the box. Omit for programs
    /// with no UI (the session then offers the terminal and files only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_port: Option<u16>,
    #[serde(default = "d_cpus")]
    pub cpus: f32,
    #[serde(default = "d_mem")]
    pub memory_mb: u32,
    #[serde(default)]
    pub network: Network,
    /// Minutes before the box saves `/out` and wipes itself.
    #[serde(default = "d_ttl")]
    pub ttl_minutes: u32,
    /// Provider keys handed to the program at boot (anthropic, gemini,
    /// openai). Passed through the environment, never written into the box.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    /// Install step run once in the box before play (its output streams to
    /// the loading screen). Skipped when the save cache still matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
    /// Extra environment for the box.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The run config this box recipe needs (see `runconfig`): a run refuses
    /// to start when it is missing or doesn't parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_config: Option<String>,
    /// `[sandbox.gpu]`: the box runs on a rented GPU pod (see `gpupod`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<gpupod::GpuSpec>,
    /// Host secrets (env var names saved in Settings, e.g. a hub token) the
    /// box may receive. A mining/verify box gets one only when the run config's
    /// `mine_secrets` lists it too. Passed in the environment, never written
    /// into the box, never logged, redacted from command output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
}

impl Default for SandboxSpec {
    fn default() -> Self {
        Self {
            image: d_image(),
            command: None,
            app_port: None,
            cpus: d_cpus(),
            memory_mb: d_mem(),
            network: Network::None,
            ttl_minutes: d_ttl(),
            keys: vec![],
            setup: None,
            env: BTreeMap::new(),
            run_config: None,
            gpu: None,
            secrets: vec![],
        }
    }
}

impl SandboxSpec {
    pub fn validate(&self) -> Result<()> {
        if self.app_port.is_some() && self.network == Network::None {
            return Err(Error::Other(
                "this cartridge serves an app but has network = \"none\"; a served app needs network = \"open\" for now".into(),
            ));
        }
        if !(0.1..=64.0).contains(&self.cpus) {
            return Err(Error::Other("sandbox cpus must be between 0.1 and 64".into()));
        }
        if !(128..=262_144).contains(&self.memory_mb) {
            return Err(Error::Other("sandbox memory_mb must be between 128 and 262144".into()));
        }
        if self.image.trim().is_empty() || self.image.contains(char::is_whitespace) {
            return Err(Error::Other("sandbox image is not valid".into()));
        }
        for k in &self.keys {
            if crate::secrets::env_var_for(k).is_none() {
                return Err(Error::Other(format!("unknown key provider `{k}` in [sandbox].keys")));
            }
        }
        for k in &self.secrets {
            if !crate::secrets::BOX_SECRETS.contains(&k.as_str()) {
                return Err(Error::Other(format!("`{k}` in [sandbox].secrets is not a secret a box may receive")));
            }
        }
        if let Some(g) = &self.gpu {
            g.validate().map_err(Error::Other)?;
            if !self.secrets.is_empty() {
                return Err(Error::Other("a GPU box ([sandbox.gpu]) is handed no secrets: remove [sandbox].secrets".into()));
            }
            if self.app_port.is_some() || self.command.is_some() {
                return Err(Error::Other("a GPU box ([sandbox.gpu]) runs commands only: no app_port or command".into()));
            }
            if !self.keys.is_empty() {
                return Err(Error::Other("a GPU box ([sandbox.gpu]) is handed no provider keys: remove [sandbox].keys".into()));
            }
        }
        Ok(())
    }
}

// --------------------------------------------------------------- session

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeKind {
    Podman,
    Local,
}

/// Who started a box. Player boxes run on a timer (`ttl_minutes`, EXTEND up
/// to MAX_TTL_MINUTES). Job boxes (Skill Miner: mine, prove, retest,
/// coverage scan; Skill Gateway runs) have no timer: the job ejects its box
/// when it ends, and the reaper ejects any job box whose job is gone.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum BoxOwner {
    #[default]
    Player,
    Miner,
    Gateway,
}

/// Held by the job that started a box for as long as the job runs. The box
/// keeps only a weak reference: once every clone of the lease is dropped (the
/// job returned, failed, or panicked), the reaper ejects the box within a
/// couple of seconds. No timer, no guesswork about how long a job may take.
#[derive(Debug, Clone, Default)]
pub struct BoxLease(Arc<()>);

impl BoxLease {
    pub fn new() -> Self {
        Self::default()
    }
    fn watch(&self) -> Weak<()> {
        Arc::downgrade(&self.0)
    }
}

/// When a box's timer runs out: `ttl` minutes from `now` for a player box,
/// never (0) for a job box.
pub fn expiry_for(owner: BoxOwner, ttl_minutes: u32, now: i64) -> i64 {
    match owner {
        BoxOwner::Player => now + ttl_minutes.clamp(1, MAX_TTL_MINUTES) as i64 * 60_000,
        _ => 0,
    }
}

/// Why the reaper should eject this box now, if it should. `lease_alive` is
/// whether the owning job still holds its lease (None: the box has no lease).
pub fn reap_reason(s: &Session, lease_alive: Option<bool>, now: i64) -> Option<&'static str> {
    if s.owner == BoxOwner::Player {
        return (s.status == SessionStatus::Running && !s.no_timer && s.expires_at <= now).then_some("timer ran out");
    }
    if lease_alive == Some(true) {
        return None;
    }
    match s.status {
        SessionStatus::Running | SessionStatus::Failed => Some("its job ended without ejecting it (safety net)"),
        // Never race a boot that's still going: only a boot whose owner died
        // long ago is cleaned up.
        SessionStatus::Booting if now - s.started_at > ORPHAN_BOOT_GRACE_MS => Some("its job ended while it was booting (safety net)"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    Booting,
    Running,
    Ejecting,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub runtime: RuntimeKind,
    pub isolated: bool,
    pub status: SessionStatus,
    pub started_at: i64,
    /// When the timer wipes the box (ms since the epoch); 0 when it has no
    /// timer (`no_timer`).
    pub expires_at: i64,
    /// A job box: no timer, it ejects when its job ends.
    pub no_timer: bool,
    /// player | miner | gateway
    pub owner: BoxOwner,
    /// The box reads the cartridge's Quick Load files (gear, Ghidra, deps)
    /// from the shared save cache, mounted in (gear read-only, the rest as
    /// a private overlay), instead of having them moved in. Several boxes of
    /// one cartridge can then run at once (parallel prove / retest).
    pub shared_cache: bool,
    /// Where the UI opens the program: `/session/<id>/` behind the server's
    /// proxy, or `http://127.0.0.1:<port>/` on the desktop. None = no app.
    pub app_url: Option<String>,
    pub host_port: Option<u16>,
    pub spec: SandboxSpec,
    pub error: Option<String>,
    /// What Play found and did (runtime, install, start, guides).
    pub play: autoplay::PlayInfo,
}

#[derive(Debug, Clone, Serialize)]
pub struct SandboxEvent {
    /// boot | updated | ended
    pub kind: String,
    pub id: String,
    pub slug: String,
    pub stage: String,
    pub pct: u8,
    pub session: Option<Session>,
    /// Files kept on eject (relative to the save folder).
    pub saved: Vec<String>,
    pub saved_to: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SandboxInfo {
    pub runtime: RuntimeKind,
    pub isolated: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EjectReport {
    pub id: String,
    pub saved: Vec<String>,
    pub saved_to: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OutFile {
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppStatus {
    pub listening: bool,
    pub started: bool,
    pub log: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecResult {
    pub code: Option<i32>,
    pub output: String,
    pub truncated: bool,
    pub timed_out: bool,
}

struct Entry {
    session: Session,
    workdir: PathBuf,
    child: Option<Child>,
    /// Dependency folder names kept in the save cache, and the cache key.
    cache_names: Vec<String>,
    cache_key: String,
    /// The cartridge pin: its Quick Load key plus a fingerprint of the
    /// cartridge's own files at boot (`cartridge_pin`).
    pin: String,
    /// Port the box's app actually opened, when it ignored `$PORT` and a
    /// bridge now forwards the published port to it.
    bridged: Option<u16>,
    /// The owning job's lease (job boxes only).
    lease: Option<Weak<()>>,
    /// Reads the save cache through shared mounts: never stashes it back.
    shared: bool,
    /// The GPU pod this box runs on (`[sandbox.gpu]`); terminated on teardown.
    pod: Option<Arc<gpupod::PodLease>>,
}

// --------------------------------------------------------------- podman

/// The pin of a cartridge: its Quick Load key (image, setup, lock files)
/// and a fingerprint of its own files (path, size, mtime; the save-cache
/// and VCS folders left out). A change to either is a different pin.
pub fn cartridge_pin(cache_key: &str, src: &Path) -> String {
    use std::hash::{Hash, Hasher};
    fn walk(d: &Path, rel: &str, h: &mut std::collections::hash_map::DefaultHasher, n: &mut usize) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        let mut es: Vec<_> = rd.flatten().collect();
        es.sort_by_key(|e| e.file_name());
        for e in es {
            if *n > 200_000 {
                return;
            }
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(ft) = e.file_type() else { continue };
            let r = format!("{rel}/{name}");
            if ft.is_dir() {
                if matches!(name.as_str(), ".dos" | ".git" | "node_modules" | "target" | ".venv" | "__pycache__") {
                    continue;
                }
                walk(&e.path(), &r, h, n);
            } else if let Ok(m) = e.metadata() {
                *n += 1;
                r.hash(h);
                m.len().hash(h);
                m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).hash(h);
            }
        }
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut n = 0usize;
    walk(src, "", &mut h, &mut n);
    format!("{cache_key}:{:016x}", h.finish())
}

/// Container name for a session.
pub fn container_name(id: &str) -> String {
    format!("dos-{id}")
}

/// `podman run` arguments. Pure so it can be unit tested. Keys are passed as
/// bare `-e NAME` so their values come from podman's own environment and
/// never appear on a command line.
pub fn podman_run_args(id: &str, spec: &SandboxSpec, cart: &Path, out: &Path, host_port: Option<u16>, base_path: &str) -> Vec<String> {
    podman_run_args_shared(id, spec, cart, out, host_port, base_path, &[])
}

/// How a shared save-cache folder is mounted into a box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareMode {
    /// Read-only bind mount: the box can't change it (gear, Ghidra, JDK).
    ReadOnly,
    /// Overlay: reads come from the shared folder, writes go to a scratch
    /// layer private to this box and are thrown away with it (npm cache,
    /// node_modules, dist).
    Overlay,
}

/// One save-cache folder mounted into a box at `/cartridge/<rel>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedMount {
    pub host: PathBuf,
    pub rel: String,
    pub mode: ShareMode,
}

/// Children of a cached `.dos` that are shared instead of copied, and how.
/// Everything else under `.dos` (home, bin, cache, env.sh, fixes: a few
/// hundred KB) is copied, so each box has its own writable copy; `skills`
/// is skipped (every box restages it).
pub const SHARED_DOS: &[(&str, ShareMode)] = &[("gear", ShareMode::ReadOnly), ("npm", ShareMode::Overlay)];

/// Split a save cache (`files/` plus its `dirs` list) into folders to mount
/// shared and paths (relative to the cartridge) to copy. Pure: unit tested.
pub fn shared_plan(files: &Path, dirs: &[String]) -> (Vec<SharedMount>, Vec<String>) {
    let (mut mounts, mut copies) = (vec![], vec![]);
    for rel in dirs.iter().filter(|r| !r.is_empty() && !r.contains("..")) {
        let from = files.join(rel);
        if rel == ".dos" && from.is_dir() {
            let mut kids: Vec<String> = std::fs::read_dir(&from).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
            kids.sort();
            for k in kids {
                if k == "skills" {
                    continue;
                }
                let child = from.join(&k);
                match SHARED_DOS.iter().find(|(n, _)| *n == k) {
                    Some((_, mode)) if child.is_dir() => mounts.push(SharedMount { host: child, rel: format!(".dos/{k}"), mode: *mode }),
                    _ => copies.push(format!(".dos/{k}")),
                }
            }
        } else if from.is_dir() {
            mounts.push(SharedMount { host: from, rel: rel.clone(), mode: ShareMode::Overlay });
        } else if from.exists() {
            copies.push(rel.clone());
        }
    }
    (mounts, copies)
}

/// `podman_run_args` plus shared save-cache mounts.
#[allow(clippy::too_many_arguments)]
pub fn podman_run_args_shared(id: &str, spec: &SandboxSpec, cart: &Path, out: &Path, host_port: Option<u16>, base_path: &str, shared: &[SharedMount]) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "run".into(),
        "-d".into(),
        "--name".into(),
        container_name(id),
        "--label".into(),
        format!("skillbridge.session={id}"),
        "--cpus".into(),
        format!("{}", spec.cpus),
        "--memory".into(),
        format!("{}m", spec.memory_mb),
        "--pids-limit".into(),
        "512".into(),
        "--cap-drop".into(),
        "ALL".into(),
        "--security-opt".into(),
        "no-new-privileges".into(),
    ];
    if spec.network == Network::None {
        a.push("--network".into());
        a.push("none".into());
    }
    a.push("-v".into());
    a.push(format!("{}:/cartridge:Z", cart.display()));
    a.push("-v".into());
    a.push(format!("{}:/out:Z", out.display()));
    for m in shared {
        a.push("-v".into());
        a.push(format!("{}:/cartridge/{}:{}", m.host.display(), m.rel, if m.mode == ShareMode::ReadOnly { "ro" } else { "O" }));
    }
    a.push("-w".into());
    a.push("/cartridge".into());
    a.push("-e".into());
    a.push("OUT_DIR=/out".into());
    a.push("-e".into());
    a.push(format!("DOS_BASE_PATH={base_path}"));
    for (k, v) in &spec.env {
        a.push("-e".into());
        a.push(format!("{k}={v}"));
    }
    if let Some(p) = spec.app_port {
        a.push("-e".into());
        a.push(format!("PORT={p}"));
        if let Some(hp) = host_port {
            a.push("-p".into());
            a.push(format!("127.0.0.1:{hp}:{p}"));
        }
    }
    for k in &spec.keys {
        if let Some(var) = crate::secrets::env_var_for(k) {
            a.push("-e".into());
            a.push(var.into());
        }
    }
    // Secrets: the name only (`-e VAR`); the value comes from podman's own
    // environment, so it is never on a command line.
    for k in spec.secrets.iter().filter(|k| crate::secrets::BOX_SECRETS.contains(&k.as_str())) {
        a.push("-e".into());
        a.push(k.clone());
    }
    a.push(spec.image.clone());
    a.push("sh".into());
    a.push("-c".into());
    a.push(spec.command.clone().unwrap_or_else(|| "sleep infinity".into()));
    a
}

/// The values of the box's declared secrets the host holds: (name, value).
pub fn box_secret_values(spec: &SandboxSpec) -> Vec<(String, String)> {
    spec.secrets
        .iter()
        .filter(|k| crate::secrets::BOX_SECRETS.contains(&k.as_str()))
        .filter_map(|k| Some((k.clone(), crate::secrets::host_key(k)?)))
        .filter(|(_, v)| v.len() >= 8)
        .collect()
}

/// A command's output with every declared secret's value replaced by its
/// name (`[HF_TOKEN redacted]`), so a skill that prints one leaks nothing
/// into logs, verify.log or a model's context.
pub fn redact_secrets(spec: &SandboxSpec, mut r: ExecResult) -> ExecResult {
    if spec.secrets.is_empty() {
        return r;
    }
    for (k, v) in box_secret_values(spec) {
        if r.output.contains(&v) {
            r.output = r.output.replace(&v, &format!("[{k} redacted]"));
        }
    }
    r
}

/// Adds `-v <host>:<path>:ro` for each extra mount, just before `-w`. No
/// extra mounts: the args are returned unchanged.
pub fn with_extra_ro(mut a: Vec<String>, extra_ro: &[(PathBuf, String)]) -> Vec<String> {
    if extra_ro.is_empty() {
        return a;
    }
    let at = a.iter().position(|x| x == "-w").unwrap_or(a.len());
    let mut add = vec![];
    for (host, path) in extra_ro {
        add.push("-v".to_string());
        add.push(format!("{}:{}:ro", host.display(), path));
    }
    a.splice(at..at, add);
    a
}

/// The container engine CLI: `SKILLBRIDGE_ENGINE` (`podman`, `docker` or a
/// path to either), else `SKILLBRIDGE_PODMAN`, else `podman` when it
/// answers `--version`, else `docker` when it does, else `podman`.
pub fn podman_bin() -> String {
    static BIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        for var in ["SKILLBRIDGE_ENGINE", "SKILLBRIDGE_PODMAN"] {
            if let Some(v) = std::env::var(var).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
                return v;
            }
        }
        let answers = |b: &str| std::process::Command::new(b).arg("--version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        if answers("podman") {
            "podman".into()
        } else if answers("docker") {
            "docker".into()
        } else {
            "podman".into()
        }
    })
    .clone()
}

/// True when the container engine is Docker (no overlay mounts, no `rm -t`).
pub fn engine_is_docker() -> bool {
    is_docker_bin(&podman_bin())
}

/// Whether an engine CLI path names Docker.
pub fn is_docker_bin(bin: &str) -> bool {
    Path::new(bin).file_name().map(|n| n.to_string_lossy().to_lowercase().contains("docker")).unwrap_or(false)
}

/// `rm -f` of a container, with podman's stop timeout where the engine has it.
fn rm_args(name: &str, secs: &str) -> Vec<String> {
    if engine_is_docker() {
        vec!["rm".into(), "-f".into(), name.into()]
    } else {
        vec!["rm".into(), "-f".into(), "-t".into(), secs.into(), name.into()]
    }
}

async fn podman_available(bin: &str) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(5), Command::new(bin).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status()).await,
        Ok(Ok(s)) if s.success()
    )
}

// --------------------------------------------------------------- manager

pub struct SandboxManager {
    root: PathBuf,
    sessions_dir: PathBuf,
    sink: EventSink,
    sessions: Mutex<HashMap<String, Entry>>,
    runtime: Mutex<Option<RuntimeKind>>,
    proxy_prefix: std::sync::Mutex<Option<String>>,
    /// Live boxes per cartridge that read its save cache through shared
    /// mounts. While any do, the cache must stay where it is, so every new
    /// box of that cartridge mounts it too instead of moving it in.
    shared_users: std::sync::Mutex<HashMap<String, usize>>,
}

/// Whether a cartridge's Quick Load files are ready to share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheState {
    /// The cartridge installs nothing: boxes need no cache.
    None,
    /// The save cache matches the cartridge (key and folders in place).
    Ready,
    /// No usable cache right now (never played, voided by a new image or
    /// lock file, or a box holds it): each box would install from scratch.
    Missing,
}

/// What a job needs to know to size a parallel batch for one cartridge.
#[derive(Debug, Clone, Serialize)]
pub struct ParallelInfo {
    pub isolated: bool,
    pub box_cpus: f32,
    pub box_memory_mb: u32,
    pub cache: CacheState,
    /// CPU caps of the boxes already running (any cartridge).
    pub live_box_cpus: f32,
    pub host_cpus: f32,
    pub mem_available_mb: u64,
    /// 1-minute load average: CPU other tenants of the host are using now.
    pub load1: f32,
}

/// The 1-minute load average (0 off Linux).
pub fn load1() -> f32 {
    std::fs::read_to_string("/proc/loadavg").ok().and_then(|t| t.split_whitespace().next()?.parse().ok()).unwrap_or(0.0)
}

/// MemAvailable from /proc/meminfo, in MB (None off Linux).
pub fn mem_available_mb() -> Option<u64> {
    let t = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb: u64 = t.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?.split_whitespace().next()?.parse().ok()?;
    Some(kb / 1024)
}

fn new_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let t = now_ms() as u64;
    let pid = std::process::id() as u64;
    format!("{:x}", (t.wrapping_mul(2654435761) ^ (pid << 20) ^ n.wrapping_mul(0x9E37_79B9)) & 0xffff_ffff_ffff)
}

fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

fn stamp() -> String {
    // Seconds since epoch is enough to keep save folders unique and sortable.
    format!("{}", now_ms() / 1000)
}

impl SandboxManager {
    pub fn new(manager: &WorkspaceManager, sink: EventSink) -> Arc<Self> {
        let root = manager.root().to_path_buf();
        let sessions_dir = root.join(".sandboxes");
        // Scratch folders left by a crash: nothing can be using them yet.
        if sessions_dir.is_dir() {
            let _ = std::fs::remove_dir_all(&sessions_dir);
        }
        Arc::new(Self {
            root,
            sessions_dir,
            sink,
            sessions: Mutex::new(HashMap::new()),
            runtime: Mutex::new(None),
            proxy_prefix: std::sync::Mutex::new(None),
            shared_users: std::sync::Mutex::new(HashMap::new()),
        })
    }

    /// The headless server serves apps under `<prefix>/<id>/`.
    pub fn set_proxy_prefix(&self, prefix: Option<String>) {
        *self.proxy_prefix.lock().unwrap() = prefix;
    }

    fn base_path(&self, id: &str) -> String {
        match self.proxy_prefix.lock().unwrap().as_deref() {
            Some(p) => format!("{}/{id}", p.trim_end_matches('/')),
            None => String::new(),
        }
    }

    fn app_url(&self, id: &str, host_port: Option<u16>) -> Option<String> {
        let hp = host_port?;
        Some(match self.proxy_prefix.lock().unwrap().as_deref() {
            Some(p) => format!("{}/{id}/", p.trim_end_matches('/')),
            None => format!("http://127.0.0.1:{hp}/"),
        })
    }

    fn emit(&self, ev: SandboxEvent) {
        (self.sink)(KernelEvent::Sandbox(Box::new(ev)));
    }

    fn log(&self, text: String) {
        (self.sink)(KernelEvent::Log { ts: now_ms(), text });
    }

    fn boot(&self, id: &str, slug: &str, stage: &str, pct: u8) {
        self.emit(SandboxEvent {
            kind: "boot".into(),
            id: id.into(),
            slug: slug.into(),
            stage: stage.into(),
            pct,
            session: None,
            saved: vec![],
            saved_to: None,
        });
    }

    fn updated(&self, s: &Session) {
        self.emit(SandboxEvent {
            kind: "updated".into(),
            id: s.id.clone(),
            slug: s.slug.clone(),
            stage: String::new(),
            pct: 100,
            session: Some(s.clone()),
            saved: vec![],
            saved_to: None,
        });
    }

    /// Tests: pin the runtime without the process-wide env var.
    #[cfg(test)]
    pub(crate) async fn force_runtime(&self, k: RuntimeKind) {
        *self.runtime.lock().await = Some(k);
    }

    /// Tests: a running miner box whose recipe declares a GPU, on `lease`
    /// (what `boot_pod` leaves behind), with an empty cartridge and /out.
    #[cfg(test)]
    pub(crate) async fn test_pod_box(&self, id: &str, slug: &str, spec: SandboxSpec, lease: Arc<gpupod::PodLease>) -> PathBuf {
        let workdir = self.sessions_dir.join(id);
        let _ = std::fs::create_dir_all(workdir.join("cartridge"));
        let _ = std::fs::create_dir_all(workdir.join("out").join("skills"));
        let rt = RuntimeKind::Podman;
        let session = Session {
            id: id.into(),
            slug: slug.into(),
            name: slug.into(),
            runtime: rt,
            isolated: rt == RuntimeKind::Podman,
            status: SessionStatus::Running,
            started_at: now_ms(),
            expires_at: 0,
            no_timer: true,
            owner: BoxOwner::Miner,
            shared_cache: false,
            app_url: None,
            host_port: None,
            spec,
            error: None,
            play: autoplay::PlayInfo::default(),
        };
        let e = Entry { session, workdir: workdir.clone(), child: None, cache_names: vec![], cache_key: String::new(), pin: String::new(), bridged: None, lease: None, shared: false, pod: Some(lease) };
        self.sessions.lock().await.insert(id.into(), e);
        workdir
    }

    /// Which runtime sessions use. `SKILLBRIDGE_SANDBOX=podman|local`, else
    /// Podman when it answers `--version`, else local.
    pub async fn runtime(&self) -> RuntimeKind {
        let mut r = self.runtime.lock().await;
        if let Some(k) = *r {
            return k;
        }
        let k = match std::env::var("SKILLBRIDGE_SANDBOX").ok().as_deref() {
            Some("podman") => RuntimeKind::Podman,
            Some("local") => RuntimeKind::Local,
            _ => {
                if podman_available(&podman_bin()).await {
                    RuntimeKind::Podman
                } else {
                    RuntimeKind::Local
                }
            }
        };
        if k == RuntimeKind::Podman && std::env::var("SKILLBRIDGE_NO_STALE_SWEEP").map(|v| v.trim() != "1").unwrap_or(true) {
            // Boxes left by a crash. Runs before the first session can start,
            // because `start` waits on this lock. SKILLBRIDGE_NO_STALE_SWEEP=1:
            // a second instance (a shadow test server) never removes the
            // live server's boxes.
            remove_stale_containers().await;
            // GPU pods past their hard stop (a crash between create and terminate).
            if let Some(api) = gpupod::RunPod::from_env() {
                tokio::spawn(async move {
                    let _ = gpupod::reap_stale(&api, gpupod::now_secs()).await;
                });
            }
        }
        *r = Some(k);
        k
    }

    pub async fn info(&self) -> SandboxInfo {
        let rt = self.runtime().await;
        SandboxInfo {
            runtime: rt,
            isolated: rt == RuntimeKind::Podman,
            detail: match rt {
                RuntimeKind::Podman => format!("Each session runs in its own {} container.", if engine_is_docker() { "Docker" } else { "Podman" }),
                RuntimeKind::Local => "No container engine (Podman or Docker) here, so sessions would run as normal processes in a scratch folder (not isolated).".into(),
            },
        }
    }

    pub async fn list(&self) -> Vec<Session> {
        let mut v: Vec<Session> = self.sessions.lock().await.values().map(|e| e.session.clone()).collect();
        v.sort_by_key(|s| s.started_at);
        v
    }

    /// The cartridge pin of a running box (see `cartridge_pin`).
    pub async fn pin(&self, id: &str) -> Option<String> {
        self.sessions.lock().await.get(id).map(|e| e.pin.clone()).filter(|p| !p.is_empty())
    }

    pub async fn get(&self, id: &str) -> Result<Session> {
        self.sessions.lock().await.get(id).map(|e| e.session.clone()).ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))
    }

    /// Host port of a running session's app (for the server's proxy).
    /// The session's /out folder on the host (what the Files tab shows).
    pub async fn out_dir(&self, id: &str) -> Option<PathBuf> {
        self.sessions.lock().await.get(id).map(|e| e.workdir.join("out"))
    }

    pub async fn app_port(&self, id: &str) -> Option<u16> {
        let s = self.sessions.lock().await;
        let e = s.get(id)?;
        (e.session.status == SessionStatus::Running).then_some(e.session.host_port).flatten()
    }

    /// Insert a cartridge into a fresh box for the player. Returns once the
    /// box is up (or failed); boot progress streams as `sandbox` events
    /// meanwhile. The box runs on its timer.
    pub async fn start(self: &Arc<Self>, manager: &WorkspaceManager, slug: &str) -> Result<Session> {
        self.start_inner(manager, slug, BoxOwner::Player, None, false, &[]).await
    }

    /// `start_job` for one of several boxes of a cartridge running at once:
    /// the save cache is mounted shared (see `Session::shared_cache`)
    /// instead of moved in. Only in containers; on the local runtime it's
    /// the same as `start_job`.
    pub async fn start_job_shared(self: &Arc<Self>, manager: &WorkspaceManager, slug: &str, owner: BoxOwner, lease: &BoxLease) -> Result<Session> {
        if owner == BoxOwner::Player {
            return Err(Error::Other("a player box isn't a job box".into()));
        }
        self.start_inner(manager, slug, owner, Some(lease.watch()), true, &[]).await
    }

    /// `start_job_shared` with extra read-only mounts (host services).
    pub async fn start_job_shared_with_mounts(self: &Arc<Self>, manager: &WorkspaceManager, slug: &str, owner: BoxOwner, lease: &BoxLease, extra_ro: &[(PathBuf, String)]) -> Result<Session> {
        if owner == BoxOwner::Player {
            return Err(Error::Other("a player box isn't a job box".into()));
        }
        self.start_inner(manager, slug, owner, Some(lease.watch()), true, extra_ro).await
    }

    /// SAFETY: take a mining/verify box off every network (after its install
    /// step). Ok(true) when it had one, Ok(false) when there was nothing to
    /// do (no network, or the local runtime, which has no network namespace).
    pub async fn seal_network(&self, id: &str) -> std::result::Result<bool, String> {
        if self.pod_of(id).await.is_some() {
            return Err("a GPU pod can't be taken off the network".into());
        }
        if self.runtime().await != RuntimeKind::Podman {
            return Ok(false);
        }
        let name = container_name(id);
        let o = Command::new(podman_bin()).args(["inspect", "--format", "{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}", &name]).output().await.map_err(|e| e.to_string())?;
        if !o.status.success() {
            return Err(format!("podman inspect: {}", String::from_utf8_lossy(&o.stderr).trim()));
        }
        let nets: Vec<String> = String::from_utf8_lossy(&o.stdout).split_whitespace().map(str::to_string).filter(|n| n != "none" && n != "host").collect();
        for n in &nets {
            let d = Command::new(podman_bin()).args(["network", "disconnect", "-f", n, &name]).output().await.map_err(|e| e.to_string())?;
            if !d.status.success() {
                return Err(format!("podman network disconnect {n}: {}", String::from_utf8_lossy(&d.stderr).trim()));
            }
        }
        Ok(!nets.is_empty())
    }

    /// Start the in-box relay of a declared host service (see `hostsvc`).
    pub async fn start_box_relay(&self, id: &str, port: u16) -> std::result::Result<(), String> {
        if self.pod_of(id).await.is_some() {
            return Err("a GPU pod can't reach host services".into());
        }
        if self.runtime().await != RuntimeKind::Podman {
            return Ok(());
        }
        let ok = Command::new(podman_bin())
            .args(["exec", "-d", "-e", &format!("SB_PORT={port}"), &container_name(id), "sh", "-c", hostsvc::IN_BOX_RELAY])
            .status()
            .await
            .map_err(|e| e.to_string())?;
        if ok.success() {
            Ok(())
        } else {
            Err(format!("the in-box relay for port {port} didn't start"))
        }
    }

    /// The cartridge's save cache as boxes would find it now.
    pub fn cache_state(&self, manager: &WorkspaceManager, slug: &str) -> Result<CacheState> {
        let ws = manager.load(slug)?;
        let plan = autoplay::plan(&ws.dir, ws.manifest.sandbox.as_ref());
        if plan.spec.setup.is_none() {
            return Ok(CacheState::None);
        }
        let dir = self.cache_dir(slug);
        let key_ok = std::fs::read_to_string(dir.join("key")).ok().as_deref() == Some(plan.cache_key(&ws.dir).as_str());
        let dirs_ok = std::fs::read_to_string(dir.join("dirs")).is_ok_and(|d| d.lines().any(|l| !l.is_empty() && dir.join("files").join(l).exists()));
        Ok(if key_ok && dirs_ok { CacheState::Ready } else { CacheState::Missing })
    }

    /// Box size, cache state and host headroom for sizing a parallel batch.
    pub async fn parallel_info(&self, manager: &WorkspaceManager, slug: &str) -> Result<ParallelInfo> {
        let ws = manager.load(slug)?;
        let plan = autoplay::plan(&ws.dir, ws.manifest.sandbox.as_ref());
        let rt = self.runtime().await;
        let live_box_cpus = self.sessions.lock().await.values().map(|e| e.session.spec.cpus).sum();
        Ok(ParallelInfo {
            isolated: rt == RuntimeKind::Podman,
            box_cpus: plan.spec.cpus,
            box_memory_mb: plan.spec.memory_mb,
            cache: self.cache_state(manager, slug)?,
            live_box_cpus,
            host_cpus: std::thread::available_parallelism().map(|n| n.get() as f32).unwrap_or(1.0),
            mem_available_mb: mem_available_mb().unwrap_or(0),
            load1: load1(),
        })
    }

    fn shared_in_use(&self, slug: &str) -> bool {
        self.shared_users.lock().unwrap().get(slug).copied().unwrap_or(0) > 0
    }

    /// Start a box for a job (Miner, Gateway). It has no timer: the job must
    /// eject it, and it's ejected by the reaper as soon as `lease` (and every
    /// clone of it) is dropped.
    pub async fn start_job(self: &Arc<Self>, manager: &WorkspaceManager, slug: &str, owner: BoxOwner, lease: &BoxLease) -> Result<Session> {
        if owner == BoxOwner::Player {
            return Err(Error::Other("a player box isn't a job box".into()));
        }
        self.start_inner(manager, slug, owner, Some(lease.watch()), false, &[]).await
    }

    /// `start_job` with extra read-only mounts (host dir, path in the box).
    /// Only agent-tools mining uses it: `/opt/sb-helpers` and
    /// `/opt/sb-fixtures`. Containers only; ignored on the local runtime.
    pub async fn start_job_with_mounts(self: &Arc<Self>, manager: &WorkspaceManager, slug: &str, owner: BoxOwner, lease: &BoxLease, extra_ro: &[(PathBuf, String)]) -> Result<Session> {
        if owner == BoxOwner::Player {
            return Err(Error::Other("a player box isn't a job box".into()));
        }
        self.start_inner(manager, slug, owner, Some(lease.watch()), false, extra_ro).await
    }

    async fn start_inner(self: &Arc<Self>, manager: &WorkspaceManager, slug: &str, owner: BoxOwner, lease: Option<Weak<()>>, want_shared: bool, extra_ro: &[(PathBuf, String)]) -> Result<Session> {
        let ws = manager.load(slug)?;
        let plan = autoplay::plan(&ws.dir, ws.manifest.sandbox.as_ref());
        let mut spec = plan.spec.clone();
        spec.validate()?;
        if owner == BoxOwner::Miner {
            // SAFETY: a mining/verify box gets only the provider keys its
            // run config declares for mining (none by default).
            let cfg = runconfig::load_or_default(manager.root(), slug);
            spec.keys.retain(|k| cfg.mine_keys.contains(k));
            // ... and only the secrets both its recipe and its run config declare.
            spec.secrets = needsverify::box_secrets(&cfg, &spec.secrets);
        }
        let rt = self.runtime().await;
        let id = new_id();
        // Share the save cache when asked, or when other boxes of this
        // cartridge already share it (it must not be moved out under them).
        // Containers only, and only a cache that matches.
        let shared = rt == RuntimeKind::Podman
            && spec.gpu.is_none()
            && spec.setup.is_some()
            && (want_shared || self.shared_in_use(slug))
            && self.cache_state(manager, slug).ok() == Some(CacheState::Ready);
        if shared {
            *self.shared_users.lock().unwrap().entry(slug.to_string()).or_default() += 1;
        }
        let ttl = spec.ttl_minutes;
        let host_port = if spec.app_port.is_some() { Some(free_port()?) } else { None };
        let now = now_ms();
        let session = Session {
            id: id.clone(),
            slug: slug.into(),
            name: ws.manifest.workspace.name.clone(),
            runtime: rt,
            isolated: rt == RuntimeKind::Podman,
            status: SessionStatus::Booting,
            started_at: now,
            expires_at: expiry_for(owner, ttl, now),
            no_timer: owner != BoxOwner::Player,
            owner,
            shared_cache: shared,
            app_url: self.app_url(&id, host_port),
            host_port,
            spec: spec.clone(),
            error: None,
            play: plan.info.clone(),
        };
        let workdir = self.sessions_dir.join(&id);
        let cache_key = plan.cache_key(&ws.dir);
        self.sessions.lock().await.insert(
            id.clone(),
            Entry {
                session: session.clone(),
                workdir: workdir.clone(),
                child: None,
                cache_names: plan.cache_names.clone(),
                cache_key: cache_key.clone(),
                pin: cartridge_pin(&cache_key, &ws.dir),
                bridged: None,
                lease,
                shared,
                pod: None,
            },
        );

        match self.boot_inner(&id, slug, &ws.dir, &workdir, &spec, rt, host_port, &cache_key, shared, extra_ro).await {
            Ok((child, quick, setup_ok)) => {
                let mut map = self.sessions.lock().await;
                let e = map.get_mut(&id).ok_or_else(|| Error::Other("session vanished during boot".into()))?;
                e.child = child;
                e.session.play.quick_load = quick;
                e.session.play.setup_status = match (&spec.setup, quick, setup_ok) {
                    // A GPU pod installs on the pod: nothing to stash for QUICK LOAD.
                    _ if spec.gpu.is_some() => if setup_ok { "pod" } else { "failed" },
                    (None, _, _) => "none",
                    (_, true, _) => "cached",
                    (_, _, true) => "done",
                    _ => "failed",
                }
                .into();
                e.session.status = SessionStatus::Running;
                // The timer starts once the box is actually up.
                let now = now_ms();
                e.session.started_at = now;
                e.session.expires_at = expiry_for(owner, ttl, now);
                let s = e.session.clone();
                drop(map);
                self.boot(&id, slug, "Ready", 100);
                self.updated(&s);
                self.log(format!("Sandbox {id}: {} is live ({})", s.name, if s.isolated { "container" } else { "local, not isolated" }));
                Ok(s)
            }
            Err(e) => {
                let msg = e.to_string();
                let _ = self.teardown(&id).await;
                self.log(format!("Sandbox {id}: boot failed: {msg}"));
                self.boot(&id, slug, &format!("Boot failed: {msg}"), 100);
                Err(Error::Other(msg))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn boot_inner(
        &self,
        id: &str,
        slug: &str,
        src: &Path,
        workdir: &Path,
        spec: &SandboxSpec,
        rt: RuntimeKind,
        host_port: Option<u16>,
        cache_key: &str,
        shared: bool,
        extra_ro: &[(PathBuf, String)],
    ) -> Result<(Option<Child>, bool, bool)> {
        self.boot(id, slug, "Reading cartridge...", 8);
        let cart = workdir.join("cartridge");
        let out = workdir.join("out");
        std::fs::create_dir_all(&out)?;
        self.boot(id, slug, "Loading cartridge files...", 30);
        {
            let (src, cart) = (src.to_path_buf(), cart.clone());
            tokio::task::spawn_blocking(move || copy_dir(&src, &cart, &["asset_graph.db", "saves", ".git", "node_modules", ".venv", ".dos"]))
                .await
                .map_err(|e| Error::Other(e.to_string()))??;
        }
        // Save cache: dependencies installed on an earlier play. Moved in,
        // or (several boxes at once) mounted shared.
        let mut mounts = vec![];
        let quick = if shared {
            let (m, n) = self.share_cache(slug, &cart);
            mounts = m;
            self.boot(id, slug, &format!("QUICK LOAD (shared): {} cached folder(s) mounted, {n} small item(s) copied", mounts.len()), 40);
            true
        } else {
            spec.gpu.is_none() && spec.setup.is_some() && self.restore_cache(slug, cache_key, &cart)
        };
        if quick && !shared {
            self.boot(id, slug, "QUICK LOAD: installed files restored from your last play", 40);
        }
        for d in [".dos/home", ".dos/bin"] {
            let _ = std::fs::create_dir_all(cart.join(d));
        }
        // The cartridge's mined skills (wet and dry) ride along, so P2 can
        // use them when the player asks how the program works.
        if let Some(root) = src.parent() {
            let _ = std::fs::remove_dir_all(cart.join(".dos/skills"));
            let n = miner::stage_for_play(root, slug, &cart);
            if n > 0 {
                self.boot(id, slug, &format!("Loading {n} mined skills for P2..."), 44);
            }
        }
        if let Some(g) = &spec.gpu {
            let ok = self.boot_pod(id, slug, g, spec, &cart).await?;
            self.boot(id, slug, "Ready", 98);
            return Ok((None, false, ok));
        }
        self.boot(id, slug, if spec.keys.is_empty() { "No keys requested" } else { "Handing over your keys (not saved in the box)..." }, 45);
        let mut keys: Vec<(String, String)> = spec
            .keys
            .iter()
            .filter_map(|k| Some((crate::secrets::env_var_for(k)?.to_string(), crate::secrets::api_key(k)?)))
            .collect();
        // Declared secrets the host holds (names in the log only, never values).
        let secrets = box_secret_values(spec);
        if !secrets.is_empty() {
            self.log(format!("Sandbox {id}: handing the box {} (environment only)", secrets.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(", ")));
        }
        keys.extend(secrets);
        let base = self.base_path(id);
        self.boot(id, slug, "Powering on the box...", 46);
        let child = match rt {
            RuntimeKind::Podman => {
                let args = with_extra_ro(podman_run_args_shared(id, spec, &cart, &out, host_port, &base, &mounts), extra_ro);
                let mut cmd = Command::new(podman_bin());
                cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
                for (k, v) in &keys {
                    cmd.env(k, v);
                }
                let res = tokio::time::timeout(Duration::from_secs(600), cmd.output())
                    .await
                    .map_err(|_| Error::Other("podman run timed out (image pull?)".into()))??;
                if !res.status.success() {
                    let err = String::from_utf8_lossy(&res.stderr);
                    return Err(Error::Other(format!("podman run failed: {}", err.trim().chars().take(400).collect::<String>())));
                }
                None
            }
            RuntimeKind::Local => match &spec.command {
                None => None,
                Some(c) => {
                    let mut cmd = Command::new("sh");
                    cmd.arg("-c")
                        .arg(c)
                        .current_dir(&cart)
                        .env_clear()
                        .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                        .env("HOME", workdir)
                        .envs(local_env(spec, &cart))
                        .env("OUT_DIR", &out)
                        .env("DOS_BASE_PATH", &base)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .kill_on_drop(true);
                    if let Some(hp) = host_port {
                        cmd.env("PORT", hp.to_string());
                    }
                    for (k, v) in &keys {
                        cmd.env(k, v);
                    }
                    #[cfg(unix)]
                    cmd.process_group(0);
                    Some(cmd.spawn()?)
                }
            },
        };
        if rt == RuntimeKind::Podman && spec.network != Network::None {
            self.boot(id, slug, "Checking basic tools (git, ps)...", 48);
            let _ = tokio::time::timeout(
                Duration::from_secs(180),
                Command::new(podman_bin())
                    .args(["exec", &container_name(id), "sh", "-c", autoplay::BASE_TOOLS])
                    .stdin(Stdio::null())
                    .output(),
            )
            .await;
        }
        let mut setup_ok = true;
        if let (Some(setup), false) = (&spec.setup, quick) {
            setup_ok = self.run_setup(id, slug, rt, &cart, spec, setup).await;
        }
        if let (Some(hp), true) = (host_port, spec.command.is_some()) {
            self.boot(id, slug, "Waiting for the app to answer...", 92);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
            loop {
                if app_answers(hp).await {
                    break;
                }
                if tokio::time::Instant::now() > deadline {
                    if let Some(mut c) = child {
                        let _ = c.kill().await;
                    }
                    return Err(Error::Other("the app never started listening on its port".into()));
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        self.boot(id, slug, "Ready", 98);
        Ok((child, quick, setup_ok))
    }

    /// GPU lane boot: rent the pod, send the cartridge, run the pod install.
    /// The lease is stored on the box at once, so every later failure path
    /// (teardown) terminates the pod.
    async fn boot_pod(&self, id: &str, slug: &str, g: &gpupod::GpuSpec, spec: &SandboxSpec, cart: &Path) -> Result<bool> {
        let api = gpupod::RunPod::from_env().ok_or_else(|| {
            Error::Other(format!("this box recipe declares a GPU ([sandbox.gpu]) but no RunPod key is set (export `{}` in the environment)", gpupod::KEY_VAR))
        })?;
        self.boot(id, slug, &format!("Renting a GPU pod (hard stop {} min, cap ${:.2})...", g.max_minutes, g.spend_cap_usd), 46);
        let log = |m: String| self.log(format!("Sandbox {id}: {m}"));
        let lease = gpupod::launch(Arc::new(api), g, id, Duration::from_secs(3), &log).await.map_err(Error::Other)?;
        if let Some(e) = self.sessions.lock().await.get_mut(id) {
            e.pod = Some(lease.clone());
        } else {
            let _ = lease.terminate().await;
            return Err(Error::Other("session vanished during boot".into()));
        }
        self.boot(id, slug, &format!("GPU pod {} ({}) is up; sending the cartridge...", lease.id, lease.gpu), 55);
        lease.push_dir(cart, "/cartridge", true, "").await.map_err(Error::Other)?;
        let Some(setup) = g.setup.clone().or_else(|| spec.setup.clone()) else { return Ok(true) };
        self.boot(id, slug, &format!("INSTALLING on the GPU pod: {setup}"), 60);
        let (r, _) = lease.run(&format!("{}({setup}) 2>&1", autoplay::GEAR_ENV), "/cartridge", &pod_env(spec, g), SETUP_TIMEOUT_SECS, 4000).await.map_err(Error::Other)?;
        let ok = r.code == Some(0);
        let tail: String = r.stdout.lines().last().unwrap_or_default().chars().take(140).collect();
        self.boot(id, slug, if ok { "Install complete on the GPU pod".to_string() } else { format!("Install on the GPU pod hit an error: {tail}") }.as_str(), 90);
        Ok(ok)
    }

    async fn pod_of(&self, id: &str) -> Option<Arc<gpupod::PodLease>> {
        self.sessions.lock().await.get(id).and_then(|e| e.pod.clone())
    }

    /// One command on the GPU pod: host /out up, run, /out back.
    async fn exec_pod(&self, lease: &gpupod::PodLease, out: &Path, spec: &SandboxSpec, command: &str, secs: u64) -> Result<ExecResult> {
        let _one = lease.lock.lock().await;
        if lease.terminated() || lease.past_deadline() {
            return Err(Error::Other("the GPU pod is past its hard stop".into()));
        }
        let g = spec.gpu.clone().unwrap_or_else(|| lease.spec.clone());
        lease.push_out(out).await.map_err(Error::Other)?;
        let (r, mut truncated) = lease.run(&format!("{}{command}", autoplay::GEAR_ENV), "/cartridge", &pod_env(spec, &g), secs, MAX_OUTPUT).await.map_err(Error::Other)?;
        lease.pull_out(out).await.map_err(Error::Other)?;
        if r.timed_out {
            return Ok(ExecResult { code: None, output: format!("(stopped after {secs} s on the GPU pod)"), truncated: false, timed_out: true });
        }
        let mut output = r.stdout;
        if output.len() > MAX_OUTPUT {
            truncated = true;
            let mut cut = output.len() - MAX_OUTPUT;
            while !output.is_char_boundary(cut) {
                cut += 1;
            }
            output = output[cut..].to_string();
        }
        Ok(ExecResult { code: r.code, output, truncated, timed_out: false })
    }

    /// Terminate a box's GPU pod and log what it cost (estimate).
    async fn finish_pod(&self, id: &str, lease: &gpupod::PodLease) {
        match lease.terminate().await {
            Ok(usd) => self.log(format!("Sandbox {id}: GPU pod {} ({}) terminated, ~${usd:.3}", lease.id, lease.gpu)),
            Err(e) => self.log(format!("Sandbox {id}: {e}")),
        }
    }

    /// Run the install step, streaming its output to the loading screen.
    /// A failed install doesn't stop play: the box stays up so the player or
    /// the co-op AI can fix it from the terminal.
    async fn run_setup(&self, id: &str, slug: &str, rt: RuntimeKind, cart: &Path, spec: &SandboxSpec, setup: &str) -> bool {
        use tokio::io::{AsyncBufReadExt, BufReader};
        self.boot(id, slug, &format!("INSTALLING: {setup}"), 50);
        let mut cmd = match rt {
            RuntimeKind::Podman => {
                let mut c = Command::new(podman_bin());
                c.args(["exec", &container_name(id), "sh", "-c", &format!("({setup}) 2>&1")]);
                c
            }
            RuntimeKind::Local => {
                let mut c = Command::new("sh");
                c.arg("-c")
                    .arg(format!("({}) 2>&1", setup.replace("/cartridge", &cart.display().to_string())))
                    .current_dir(cart)
                    .env_clear()
                    .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                    .envs(local_env(spec, cart));
                c
            }
        };
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        let Ok(mut child) = cmd.spawn() else {
            self.boot(id, slug, "Install couldn't start", 90);
            return false;
        };
        let mut lines = BufReader::new(child.stdout.take().expect("piped")).lines();
        let (mut n, mut last) = (0u32, std::time::Instant::now());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(SETUP_TIMEOUT_SECS);
        loop {
            match tokio::time::timeout_at(deadline, lines.next_line()).await {
                Ok(Ok(Some(line))) => {
                    n += 1;
                    let line = line.trim();
                    if !line.is_empty() && last.elapsed() > Duration::from_millis(150) {
                        last = std::time::Instant::now();
                        // Creep toward 90% so the bar always moves.
                        let pct = 50 + (40.0 * (1.0 - (-(n as f64) / 120.0).exp())) as u8;
                        self.boot(id, slug, &format!("> {}", line.chars().take(140).collect::<String>()), pct);
                    }
                }
                Ok(Ok(None)) | Ok(Err(_)) => break,
                Err(_) => {
                    let _ = child.kill().await;
                    self.boot(id, slug, "Install took too long; opening the box anyway", 90);
                    return false;
                }
            }
        }
        let ok = matches!(child.wait().await, Ok(s) if s.success());
        self.boot(id, slug, if ok { "Install complete" } else { "Install hit an error; the box is open so you can fix it" }, 90);
        ok
    }

    fn cache_dir(&self, slug: &str) -> PathBuf {
        self.root.join(".play-cache").join(slug)
    }

    /// Move cached dependency folders into a fresh cartridge copy. True when
    /// the cache matched and was used.
    fn restore_cache(&self, slug: &str, key: &str, cart: &Path) -> bool {
        let dir = self.cache_dir(slug);
        if std::fs::read_to_string(dir.join("key")).ok().as_deref() != Some(key) {
            // A new image or lock file voids the installed packages, but the
            // gear a cartridge fetched (tools under .dos/gear plus the vars
            // in .dos/env.sh) doesn't depend on them: carry it over.
            for rel in [".dos/gear", ".dos/env.sh"] {
                let from = dir.join("files").join(rel);
                if from.exists() {
                    let to = cart.join(rel);
                    if let Some(p) = to.parent() {
                        let _ = std::fs::create_dir_all(p);
                    }
                    // Copy, never move: the cache keeps its gear until a
                    // finished play stashes a new cache that has it.
                    if !to.exists() {
                        if from.is_dir() {
                            let _ = copy_dir(&from, &to, &[]);
                        } else {
                            let _ = std::fs::copy(&from, &to);
                        }
                    }
                }
            }
            return false;
        }
        let Ok(list) = std::fs::read_to_string(dir.join("dirs")) else { return false };
        let mut any = false;
        for rel in list.lines().filter(|l| !l.is_empty() && !l.contains("..")) {
            let (from, to) = (dir.join("files").join(rel), cart.join(rel));
            if let Some(p) = to.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            if move_dir(&from, &to) {
                any = true;
            }
        }
        // The cache is now inside this session; it comes back on eject.
        let _ = std::fs::remove_dir_all(&dir);
        any
    }

    /// Shared Quick Load: copy the cache's small files into the cartridge
    /// copy and return the big folders to mount (their mount points are
    /// made here). The cache itself is never moved or changed.
    fn share_cache(&self, slug: &str, cart: &Path) -> (Vec<SharedMount>, usize) {
        let dir = self.cache_dir(slug);
        let dirs: Vec<String> = std::fs::read_to_string(dir.join("dirs")).unwrap_or_default().lines().map(String::from).collect();
        let (mut mounts, mut copies) = shared_plan(&dir.join("files"), &dirs);
        // Docker has no overlay (`:O`) volumes: those folders are copied
        // into the box's own cartridge copy instead (same result: the box
        // can write, the cache never changes).
        if engine_is_docker() {
            let (keep, over): (Vec<SharedMount>, Vec<SharedMount>) = mounts.into_iter().partition(|m| m.mode == ShareMode::ReadOnly);
            mounts = keep;
            copies.extend(over.into_iter().map(|m| m.rel));
        }
        let mut n = 0;
        for rel in &copies {
            let (from, to) = (dir.join("files").join(rel), cart.join(rel));
            if let Some(p) = to.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            let ok = if from.is_dir() { copy_dir(&from, &to, &[]).is_ok() } else { std::fs::copy(&from, &to).is_ok() };
            n += ok as usize;
        }
        for m in &mounts {
            let _ = std::fs::create_dir_all(cart.join(&m.rel));
        }
        (mounts, n)
    }

    /// Move a finished play's dependency folders into the save cache.
    fn stash_cache(&self, slug: &str, key: &str, cart: &Path, names: &[String]) -> usize {
        let dirs = autoplay::find_cache_dirs(cart, names);
        if dirs.is_empty() {
            return 0;
        }
        let dir = self.cache_dir(slug);
        let _ = std::fs::remove_dir_all(&dir);
        let mut kept = vec![];
        for rel in &dirs {
            let to = dir.join("files").join(rel);
            if let Some(p) = to.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            if move_dir(&cart.join(rel), &to) {
                kept.push(rel.clone());
            }
        }
        let _ = std::fs::write(dir.join("dirs"), kept.join("\n"));
        let _ = std::fs::write(dir.join("key"), key);
        kept.len()
    }

    /// PRESS START: run the cartridge's start command in the background,
    /// serving on `$PORT`. `command` overrides the detected one.
    pub async fn start_app(&self, id: &str, command: Option<String>) -> Result<Session> {
        let (rt, cart, spec, start, workdir, host_port) = {
            let map = self.sessions.lock().await;
            let e = map.get(id).ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))?;
            if e.session.status != SessionStatus::Running {
                return Err(Error::Other("the box isn't running".into()));
            }
            (e.session.runtime, e.workdir.join("cartridge"), e.session.spec.clone(), e.session.play.start.clone(), e.workdir.clone(), e.session.host_port)
        };
        let cmdline = command.filter(|c| !c.trim().is_empty()).or(start).ok_or_else(|| Error::Other("nothing to start: type a command".into()))?;
        // Inside a container the app serves on its own port (published to a
        // host port); a local process has to take the host port itself.
        let port = match (rt, host_port) {
            (RuntimeKind::Local, Some(hp)) => hp,
            _ => spec.app_port.unwrap_or(autoplay::APP_PORT),
        };
        let full = format!("{}export PORT={port}; {cmdline}", autoplay::GEAR_ENV);
        let child = match rt {
            RuntimeKind::Podman => {
                let res = Command::new(podman_bin())
                    .args(["exec", "-d", &container_name(id), "sh", "-c", &format!("({full}) > /tmp/dos-app.log 2>&1")])
                    .stdin(Stdio::null())
                    .output()
                    .await?;
                if !res.status.success() {
                    return Err(Error::Other(format!("couldn't start: {}", String::from_utf8_lossy(&res.stderr).trim())));
                }
                None
            }
            RuntimeKind::Local => {
                let log = std::fs::File::create(workdir.join("app.log"))?;
                let mut c = Command::new("sh");
                c.arg("-c")
                    .arg(full.replace("/cartridge", &cart.display().to_string()))
                    .current_dir(&cart)
                    .env_clear()
                    .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                    .envs(local_env(&spec, &cart))
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(log.try_clone()?))
                    .stderr(Stdio::from(log))
                    .kill_on_drop(true);
                #[cfg(unix)]
                c.process_group(0);
                Some(c.spawn()?)
            }
        };
        let mut map = self.sessions.lock().await;
        let e = map.get_mut(id).ok_or_else(|| Error::Other("session ended".into()))?;
        if let Some(c) = child {
            if let Some(mut old) = e.child.replace(c) {
                kill_group(&mut old).await;
            }
        }
        e.session.play.started = true;
        e.session.play.start = Some(cmdline.clone());
        let s = e.session.clone();
        drop(map);
        self.log(format!("Sandbox {id}: started `{cmdline}`"));
        self.updated(&s);
        Ok(s)
    }

    /// Whether the app answers yet, plus the tail of its output.
    pub async fn app_status(&self, id: &str) -> Result<AppStatus> {
        let (rt, hp, started, workdir) = {
            let map = self.sessions.lock().await;
            let e = map.get(id).ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))?;
            (e.session.runtime, e.session.host_port, e.session.play.started, e.workdir.clone())
        };
        let mut listening = match hp {
            Some(p) => app_answers(p).await,
            None => false,
        };
        // Many dev servers ignore $PORT and bind 127.0.0.1 on their own port.
        // Find it and bridge the published port to it, so any app shows up.
        if !listening && started && rt == RuntimeKind::Podman {
            if let Some(hp) = hp {
                listening = self.bridge(id).await && app_answers(hp).await;
            }
        }
        let log = match rt {
            RuntimeKind::Podman => match tokio::time::timeout(
                Duration::from_secs(5),
                Command::new(podman_bin()).args(["exec", &container_name(id), "sh", "-c", "tail -n 40 /tmp/dos-app.log 2>/dev/null"]).output(),
            )
            .await
            {
                Ok(Ok(o)) => String::from_utf8_lossy(&o.stdout).into_owned(),
                _ => String::new(),
            },
            RuntimeKind::Local => std::fs::read_to_string(workdir.join("app.log"))
                .map(|t| t.lines().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"))
                .unwrap_or_default(),
        };
        Ok(AppStatus { listening, started, log })
    }

    /// Start a forwarder from the app port to whatever port the app opened.
    async fn bridge(&self, id: &str) -> bool {
        let (app_port, done) = {
            let map = self.sessions.lock().await;
            let Some(e) = map.get(id) else { return false };
            (e.session.spec.app_port.unwrap_or(autoplay::APP_PORT), e.bridged.is_some())
        };
        if done {
            return true;
        }
        let out = match tokio::time::timeout(
            Duration::from_secs(5),
            Command::new(podman_bin()).args(["exec", &container_name(id), "sh", "-c", "cat /proc/net/tcp /proc/net/tcp6 2>/dev/null"]).output(),
        )
        .await
        {
            Ok(Ok(o)) => String::from_utf8_lossy(&o.stdout).into_owned(),
            _ => return false,
        };
        let Some(target) = listening_ports(&out).into_iter().find(|p| *p != app_port) else { return false };
        let ok = Command::new(podman_bin())
            .args(["exec", "-d", "-e", &format!("DOS_FROM={app_port}"), "-e", &format!("DOS_TO={target}"), &container_name(id), "sh", "-c", BRIDGE])
            .status()
            .await
            .is_ok_and(|s| s.success());
        if ok {
            if let Some(e) = self.sessions.lock().await.get_mut(id) {
                e.bridged = Some(target);
            }
            self.log(format!("Sandbox {id}: app opened port {target}; bridged it to the screen"));
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        ok
    }

    /// The co-op AI's view of a session: the cartridge copy and what Play found.
    pub async fn coop_context(&self, id: &str) -> Result<(PathBuf, Session)> {
        let map = self.sessions.lock().await;
        let e = map.get(id).ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))?;
        Ok((e.workdir.join("cartridge"), e.session.clone()))
    }

    pub async fn extend(&self, id: &str, minutes: u32) -> Result<Session> {
        let mut map = self.sessions.lock().await;
        let e = map.get_mut(id).ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))?;
        if e.session.no_timer {
            // A job box has no timer to extend: it ends with its job.
            return Ok(e.session.clone());
        }
        let cap = e.session.started_at + MAX_TTL_MINUTES as i64 * 60_000;
        e.session.expires_at = (e.session.expires_at + minutes.min(MAX_TTL_MINUTES) as i64 * 60_000).min(cap);
        let s = e.session.clone();
        drop(map);
        self.updated(&s);
        Ok(s)
    }

    pub async fn files(&self, id: &str) -> Result<Vec<OutFile>> {
        let out = {
            let map = self.sessions.lock().await;
            map.get(id).map(|e| e.workdir.join("out")).ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))?
        };
        let mut v = vec![];
        walk(&out, &out, &mut v);
        v.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(v)
    }

    /// Run one command in the box (the browser terminal). Not interactive.
    pub async fn exec(&self, id: &str, command: &str) -> Result<ExecResult> {
        self.exec_for(id, command, EXEC_TIMEOUT_SECS).await
    }

    /// `exec` with its own time limit (the Skill Gateway runs a skill's
    /// run.sh for up to 10 minutes).
    pub async fn exec_for(&self, id: &str, command: &str, secs: u64) -> Result<ExecResult> {
        let (rt, cart, out, status, spec, slug) = {
            let map = self.sessions.lock().await;
            let e = map.get(id).ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))?;
            (e.session.runtime, e.workdir.join("cartridge"), e.workdir.join("out"), e.session.status, e.session.spec.clone(), e.session.slug.clone())
        };
        if status != SessionStatus::Running {
            return Err(Error::Other("the box isn't running".into()));
        }
        // Agent event feed (skipped when nobody listens): start, end with
        // exit, then what landed in /out (scanned in the background).
        let started_ms = now_ms();
        crate::agent_events::exec_started(id, &slug, command);
        let r = self.exec_raw(rt, id, &cart, &out, &spec, command, secs).await.map(|x| redact_secrets(&spec, x));
        match &r {
            Ok(x) => crate::agent_events::exec_ended(id, &slug, command, x.code, x.timed_out),
            Err(_) => crate::agent_events::exec_ended(id, &slug, command, None, false),
        }
        crate::agent_events::files_after(id, &slug, out, started_ms - 1);
        r
    }

    /// `exec_for` on a pseudo-terminal, typing `keys` into it (see `pty`).
    /// In the box with `script` when it has it; otherwise on a host-side pty
    /// (`podman exec -i -t`, or the local shell). A GPU pod has no host-side
    /// fallback: there the box must carry `script`.
    pub async fn exec_tty(&self, id: &str, command: &str, keys: &[Vec<u8>], secs: u64) -> Result<ExecResult> {
        let r = self.exec_for(id, &pty::wrap(command, keys), secs).await?;
        if !pty::no_script(r.code, &r.output) {
            return Ok(ExecResult { output: pty::clean_output(&r.output), ..r });
        }
        self.exec_host_pty(id, command, keys, secs).await
    }

    #[cfg(unix)]
    async fn exec_host_pty(&self, id: &str, command: &str, keys: &[Vec<u8>], secs: u64) -> Result<ExecResult> {
        let (rt, cart, out, status, spec, slug) = {
            let map = self.sessions.lock().await;
            let e = map.get(id).ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))?;
            (e.session.runtime, e.workdir.join("cartridge"), e.workdir.join("out"), e.session.status, e.session.spec.clone(), e.session.slug.clone())
        };
        if status != SessionStatus::Running {
            return Err(Error::Other("the box isn't running".into()));
        }
        if self.pod_of(id).await.is_some() {
            return Err(Error::Other("no `script` in the GPU pod, so no pseudo-terminal there".into()));
        }
        let cmd = match rt {
            RuntimeKind::Podman => {
                let mut c = std::process::Command::new(podman_bin());
                let full = format!("{}{}", autoplay::GEAR_ENV, pty::foreground_timeouts(command));
                c.args(["exec", "-i", "-t", &container_name(id), "sh", "-c", &full]);
                c
            }
            RuntimeKind::Local => {
                let mut c = std::process::Command::new("sh");
                c.arg("-c")
                    .arg(pty::foreground_timeouts(command))
                    .current_dir(&cart)
                    .env_clear()
                    .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                    .env("HOME", cart.parent().unwrap_or(&cart))
                    .envs(local_env(&spec, &cart))
                    .env("OUT_DIR", &out)
                    .env("TERM", "xterm");
                c
            }
        };
        let started_ms = now_ms();
        crate::agent_events::exec_started(id, &slug, command);
        let keys = keys.to_vec();
        let r = tokio::task::spawn_blocking(move || pty::run_on_host_pty(cmd, keys, secs, MAX_OUTPUT)).await.map_err(|e| Error::Other(e.to_string()))?;
        let r = match r {
            Ok((code, output, timed_out)) => {
                let output = redact_secrets(&spec, ExecResult { code, output, truncated: false, timed_out }).output;
                let output = if timed_out { format!("{output}\n(stopped after {secs} s; use PRESS START for servers and long jobs)") } else { output };
                Ok(ExecResult { code, truncated: output.len() >= MAX_OUTPUT, output, timed_out })
            }
            Err(e) => Err(Error::Other(format!("host pseudo-terminal: {e}"))),
        };
        match &r {
            Ok(x) => crate::agent_events::exec_ended(id, &slug, command, x.code, x.timed_out),
            Err(_) => crate::agent_events::exec_ended(id, &slug, command, None, false),
        }
        crate::agent_events::files_after(id, &slug, out, started_ms - 1);
        r
    }

    #[cfg(not(unix))]
    async fn exec_host_pty(&self, _id: &str, _command: &str, _keys: &[Vec<u8>], _secs: u64) -> Result<ExecResult> {
        Err(Error::Other("no `script` in the box and no host pseudo-terminal on this OS".into()))
    }

    /// Quick check that a box can still run a verify: it's running and, in
    /// a container, answers a command with /cartridge, $OUT_DIR/skills and
    /// a writable /tmp in place. Not on the agent event feed.
    pub async fn healthy(&self, id: &str) -> bool {
        let (rt, cart, out, status, spec) = {
            let map = self.sessions.lock().await;
            let Some(e) = map.get(id) else { return false };
            (e.session.runtime, e.workdir.join("cartridge"), e.workdir.join("out"), e.session.status, e.session.spec.clone())
        };
        if status != SessionStatus::Running {
            return false;
        }
        if rt == RuntimeKind::Local {
            return cart.is_dir() && out.join("skills").is_dir();
        }
        matches!(
            self.exec_raw(rt, id, &cart, &out, &spec, BOX_HEALTH, 20).await,
            Ok(r) if r.code == Some(0) && r.output.contains("dos-box-ok")
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn exec_raw(&self, rt: RuntimeKind, id: &str, cart: &Path, out: &Path, spec: &SandboxSpec, command: &str, secs: u64) -> Result<ExecResult> {
        if let Some(lease) = self.pod_of(id).await {
            return self.exec_pod(&lease, out, spec, command, secs).await;
        }
        let mut cmd = match rt {
            RuntimeKind::Podman => {
                let mut c = Command::new(podman_bin());
                let full = format!("{}{command}", autoplay::GEAR_ENV);
                c.args(["exec", &container_name(id), "sh", "-c", &full]);
                c
            }
            RuntimeKind::Local => {
                let mut c = Command::new("sh");
                c.arg("-c")
                    .arg(command)
                    .current_dir(cart)
                    .env_clear()
                    .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                    .env("HOME", cart.parent().unwrap_or(cart))
                    .envs(local_env(spec, cart))
                    .env("OUT_DIR", out);
                c
            }
        };
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(secs), cmd.output()).await {
            Err(_) => Ok(ExecResult {
                code: None,
                output: format!("(stopped after {secs} s; use PRESS START for servers and long jobs)"),
                truncated: false,
                timed_out: true,
            }),
            Ok(res) => {
                let res = res?;
                let mut out = String::from_utf8_lossy(&res.stdout).into_owned();
                out.push_str(&String::from_utf8_lossy(&res.stderr));
                let truncated = out.len() > MAX_OUTPUT;
                if truncated {
                    let mut cut = MAX_OUTPUT;
                    while !out.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    out.truncate(cut);
                }
                Ok(ExecResult { code: res.status.code(), output: out, truncated, timed_out: false })
            }
        }
    }

    /// Eject: optionally keep `/out` in the cartridge's save data, then wipe
    /// the box and its scratch folder.
    pub async fn eject(&self, id: &str, save: bool, reason: &str) -> Result<EjectReport> {
        let (slug, workdir) = {
            let mut map = self.sessions.lock().await;
            let e = map.get_mut(id).ok_or_else(|| Error::Other(format!("no sandbox session `{id}`")))?;
            if e.session.status == SessionStatus::Ejecting {
                return Err(Error::Other("already ejecting".into()));
            }
            e.session.status = SessionStatus::Ejecting;
            (e.session.slug.clone(), e.workdir.clone())
        };
        if let (true, Some(lease)) = (save, self.pod_of(id).await) {
            let _one = lease.lock.lock().await;
            if !lease.terminated() {
                if let Err(e) = lease.pull_out(&workdir.join("out")).await {
                    self.log(format!("Sandbox {id}: couldn't copy /out back from the GPU pod ({e})"));
                }
            }
        }
        let mut saved = vec![];
        let mut saved_to = None;
        if save {
            let out = workdir.join("out");
            let mut files = vec![];
            walk(&out, &out, &mut files);
            if !files.is_empty() {
                let dest = self.root.join(&slug).join("state").join("saves").join(format!("sandbox-{}-{id}", stamp()));
                let (o, d) = (out.clone(), dest.clone());
                tokio::task::spawn_blocking(move || copy_regular(&o, &d)).await.map_err(|e| Error::Other(e.to_string()))??;
                saved = files.into_iter().map(|f| f.path).collect();
                saved_to = Some(dest.strip_prefix(&self.root).unwrap_or(&dest).display().to_string());
            }
        }
        self.stop_runtime(id).await;
        let cache = {
            let map = self.sessions.lock().await;
            map.get(id).and_then(|e| {
                let st = e.session.play.setup_status.as_str();
                // A box that shared the cache only had mount points.
                (!e.shared && (st == "done" || st == "cached")).then(|| (e.cache_key.clone(), e.cache_names.clone()))
            })
        };
        if let Some((key, names)) = cache {
            let kept = self.stash_cache(&slug, &key, &workdir.join("cartridge"), &names);
            if kept > 0 {
                self.log(format!("Sandbox {id}: saved installed files for QUICK LOAD next time"));
            }
        }
        self.teardown(id).await?;
        self.log(format!(
            "Sandbox {id}: ejected ({reason}); {}",
            if saved.is_empty() { "nothing kept".to_string() } else { format!("kept {} file(s)", saved.len()) }
        ));
        self.emit(SandboxEvent {
            kind: "ended".into(),
            id: id.into(),
            slug,
            stage: reason.into(),
            pct: 100,
            session: None,
            saved: saved.clone(),
            saved_to: saved_to.clone(),
        });
        Ok(EjectReport { id: id.into(), saved, saved_to })
    }

    /// Stop the box (container or process group) but keep its files.
    async fn stop_runtime(&self, id: &str) {
        if let Some(lease) = self.pod_of(id).await {
            self.finish_pod(id, &lease).await;
            return;
        }
        let mut map = self.sessions.lock().await;
        let Some(e) = map.get_mut(id) else { return };
        match e.session.runtime {
            RuntimeKind::Podman => {
                drop(map);
                let _ = tokio::time::timeout(
                    Duration::from_secs(30),
                    Command::new(podman_bin()).args(rm_args(&container_name(id), "2")).stdout(Stdio::null()).stderr(Stdio::null()).status(),
                )
                .await;
            }
            RuntimeKind::Local => {
                if let Some(mut c) = e.child.take() {
                    drop(map);
                    kill_group(&mut c).await;
                }
            }
        }
    }

    /// Stop the program / container and delete the scratch folder.
    async fn teardown(&self, id: &str) -> Result<()> {
        let entry = self.sessions.lock().await.remove(id);
        let Some(mut e) = entry else { return Ok(()) };
        if let Some(lease) = e.pod.take() {
            // Always: whatever ended the box, its pod goes too.
            if !lease.terminated() {
                self.finish_pod(id, &lease).await;
            }
            let wd = e.workdir.clone();
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(wd)).await;
            return Ok(());
        }
        if e.shared {
            let mut u = self.shared_users.lock().unwrap();
            if let Some(c) = u.get_mut(&e.session.slug) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    u.remove(&e.session.slug);
                }
            }
        }
        match e.session.runtime {
            RuntimeKind::Podman => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(30),
                    Command::new(podman_bin()).args(rm_args(&container_name(id), "2")).stdout(Stdio::null()).stderr(Stdio::null()).status(),
                )
                .await;
            }
            RuntimeKind::Local => {
                if let Some(c) = e.child.as_mut() {
                    kill_group(c).await;
                }
            }
        }
        let wd = e.workdir.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(wd)).await;
        Ok(())
    }

    /// Save + wipe every player box whose timer ran out and every job box
    /// whose job is gone. Returns their ids.
    pub async fn reap_expired(&self) -> Vec<String> {
        let now = now_ms();
        let due: Vec<(String, &'static str)> = self
            .sessions
            .lock()
            .await
            .values()
            .filter_map(|e| {
                let alive = e.lease.as_ref().map(|w| w.strong_count() > 0);
                reap_reason(&e.session, alive, now).map(|r| (e.session.id.clone(), r))
            })
            .collect();
        for (id, why) in &due {
            if why.contains("safety net") {
                self.log(format!("Sandbox {id}: {why}"));
            }
            let _ = self.eject(id, true, why).await;
        }
        due.into_iter().map(|(id, _)| id).collect()
    }

    /// Eject, now, every job box whose job is gone (what the reaper would do
    /// on its next tick). Jobs call it when they end so the next one never
    /// overlaps a box that's still being cleaned up.
    pub async fn reap_orphans(&self) -> Vec<String> {
        let now = now_ms();
        let due: Vec<(String, &'static str)> = self
            .sessions
            .lock()
            .await
            .values()
            .filter(|e| e.session.owner != BoxOwner::Player)
            .filter_map(|e| {
                let alive = e.lease.as_ref().map(|w| w.strong_count() > 0);
                reap_reason(&e.session, alive, now).map(|r| (e.session.id.clone(), r))
            })
            .collect();
        for (id, why) in &due {
            self.log(format!("Sandbox {id}: {why}"));
            let _ = self.eject(id, true, why).await;
        }
        due.into_iter().map(|(id, _)| id).collect()
    }

    pub fn spawn_reaper(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let Some(m) = me.upgrade() else { break };
                m.reap_expired().await;
            }
        });
    }

    /// On shutdown: keep everyone's results, wipe every box.
    pub async fn eject_all(&self) {
        let ids: Vec<String> = self.sessions.lock().await.keys().cloned().collect();
        for id in ids {
            let _ = self.eject(&id, true, "SkillBridge stopped").await;
        }
    }
}

async fn remove_stale_containers() {
    if let Ok(Ok(out)) = tokio::time::timeout(
        Duration::from_secs(20),
        Command::new(podman_bin()).args(["ps", "-aq", "--filter", "label=skillbridge.session"]).output(),
    )
    .await
    {
        for cid in String::from_utf8_lossy(&out.stdout).split_whitespace() {
            let _ = Command::new(podman_bin()).args(["rm", "-f", cid]).status().await;
        }
    }
}

/// Kill a local session's whole process group.
async fn kill_group(c: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = c.id() {
        let group = format!("-{pid}");
        let _ = Command::new("kill").args(["-s", "TERM", "--", &group]).status().await;
        if tokio::time::timeout(Duration::from_secs(2), c.wait()).await.is_err() {
            let _ = Command::new("kill").args(["-s", "KILL", "--", &group]).status().await;
        }
    }
    let _ = c.kill().await;
}

/// The box's environment for the local runtime: `/cartridge` paths point at
/// the scratch copy instead.
fn local_env(spec: &SandboxSpec, cart: &Path) -> Vec<(String, String)> {
    let c = cart.display().to_string();
    spec.env
        .iter()
        .filter(|(k, _)| k.as_str() != "PATH")
        .map(|(k, v)| (k.clone(), v.replace("/cartridge", &c)))
        .chain(spec.env.get("PATH").map(|p| {
            let host = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
            let own: Vec<String> = p.split(':').filter(|x| x.starts_with("/cartridge")).map(|x| x.replace("/cartridge", &c)).collect();
            ("PATH".to_string(), format!("{}:{host}", own.join(":")))
        }))
        .collect()
}

/// The box health check (see `healthy`).
/// Environment of a command on a GPU pod (what a container box gets from
/// `podman run -e`, plus the recipe's GPU env). Never provider keys.
fn pod_env(spec: &SandboxSpec, g: &gpupod::GpuSpec) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = spec.env.clone();
    env.extend(g.env.clone());
    env.insert("OUT_DIR".into(), "/out".into());
    env
}

const BOX_HEALTH: &str = "test -d /cartridge && test -d \"${OUT_DIR:-/out}/skills\" && test -w /tmp && echo dos-box-ok";

/// Forwarder run inside the box: node or python, whichever the image has.
const BRIDGE: &str = r#"if command -v node >/dev/null 2>&1; then exec node -e "const n=require('net');n.createServer(c=>{const s=n.connect(+process.env.DOS_TO,'127.0.0.1');c.pipe(s);s.pipe(c);s.on('error',()=>c.destroy());c.on('error',()=>s.destroy())}).listen(+process.env.DOS_FROM,'0.0.0.0')"; elif command -v python3 >/dev/null 2>&1; then exec python3 -c "
import os,socket,threading
F,T=int(os.environ['DOS_FROM']),int(os.environ['DOS_TO'])
def pipe(a,b):
    try:
        while True:
            d=a.recv(65536)
            if not d: break
            b.sendall(d)
    except OSError: pass
    finally:
        a.close(); b.close()
l=socket.socket(); l.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); l.bind(('0.0.0.0',F)); l.listen(64)
while True:
    c,_=l.accept()
    try: s=socket.create_connection(('127.0.0.1',T))
    except OSError: c.close(); continue
    threading.Thread(target=pipe,args=(c,s),daemon=True).start(); threading.Thread(target=pipe,args=(s,c),daemon=True).start()
"; fi"#;

/// Ports in LISTEN state from /proc/net/tcp(6) text, lowest first.
pub fn listening_ports(proc_net: &str) -> Vec<u16> {
    let mut v: Vec<u16> = proc_net
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 4 || f[3] != "0A" {
                return None;
            }
            u16::from_str_radix(f[1].rsplit(':').next()?, 16).ok()
        })
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Copy only real files and folders out of a box: links made inside the box
/// are dropped so they can never point the save data at host files.
fn copy_regular(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)?.flatten() {
        let ft = e.file_type()?;
        let to = dst.join(e.file_name());
        if ft.is_dir() {
            copy_regular(&e.path(), &to)?;
        } else if ft.is_file() {
            std::fs::copy(e.path(), &to)?;
        }
    }
    Ok(())
}

/// Rename a folder; copy then delete when it crosses filesystems.
pub(crate) fn move_dir(from: &Path, to: &Path) -> bool {
    if !from.is_dir() {
        return false;
    }
    if std::fs::rename(from, to).is_ok() {
        return true;
    }
    if copy_dir(from, to, &[]).is_ok() {
        let _ = std::fs::remove_dir_all(from);
        return true;
    }
    false
}

/// True once something answers HTTP on the port. A bare TCP connect isn't
/// enough: Podman's port forwarder accepts before the app is listening.
async fn app_answers(port: u16) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let fut = async {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        s.write_all(b"HEAD / HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").await.ok()?;
        let mut buf = [0u8; 16];
        let n = s.read(&mut buf).await.ok()?;
        (n > 0 && buf.starts_with(b"HTTP/")).then_some(())
    };
    matches!(tokio::time::timeout(Duration::from_secs(3), fut).await, Ok(Some(())))
}

fn walk(base: &Path, dir: &Path, out: &mut Vec<OutFile>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            walk(base, &p, out);
        } else if ft.is_file() {
            let bytes = e.metadata().map(|m| m.len()).unwrap_or(0);
            out.push(OutFile { path: p.strip_prefix(base).unwrap_or(&p).display().to_string(), bytes });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_ro_mounts_only_when_asked() {
        let base = podman_run_args("abc", &SandboxSpec::default(), Path::new("/w/c"), Path::new("/w/o"), None, "");
        assert_eq!(with_extra_ro(base.clone(), &[]), base);
        let a = with_extra_ro(base.clone(), &[(PathBuf::from("/h/helpers"), "/opt/sb-helpers".into()), (PathBuf::from("/h/fx"), "/opt/sb-fixtures".into())]);
        assert_eq!(a.len(), base.len() + 4);
        let w = a.iter().position(|x| x == "-w").unwrap();
        assert_eq!(&a[w - 4..w], &["-v", "/h/helpers:/opt/sb-helpers:ro", "-v", "/h/fx:/opt/sb-fixtures:ro"]);
    }

    #[test]
    fn finds_listening_ports() {
        let t = "  sl  local_address rem_address   st\n   0: 0100007F:1446 00000000:0000 0A 0\n   1: 00000000:1EB4 00000000:0000 0A 0\n   2: 0100007F:1446 0100007F:9C40 01 0\n";
        assert_eq!(listening_ports(t), vec![5190, 7860]);
    }

    #[test]
    fn a_recipe_without_gpu_is_unchanged_and_a_gpu_recipe_is_checked() {
        let plain: SandboxSpec = toml::from_str("image = \"docker.io/library/python:3.12-slim\"").unwrap();
        assert_eq!(plain.gpu, None);
        assert!(!serde_json::to_string(&plain).unwrap().contains("gpu"));
        assert!(!toml::to_string(&plain).unwrap().contains("gpu"));
        assert_eq!(podman_run_args("a", &plain, Path::new("/c"), Path::new("/o"), None, ""), podman_run_args("a", &SandboxSpec { image: plain.image.clone(), ..Default::default() }, Path::new("/c"), Path::new("/o"), None, ""));
        let t = "image = \"docker.io/library/python:3.12-slim\"\nnetwork = \"open\"\n[gpu]\ntypes = [\"NVIDIA RTX A4000\"]\nimage = \"runpod/pytorch:x\"\nmax_minutes = 20\nspend_cap_usd = 2.0\n";
        let g: SandboxSpec = toml::from_str(t).unwrap();
        assert!(g.validate().is_ok());
        assert_eq!(g.gpu.as_ref().unwrap().max_minutes, 20);
        let mut k = g.clone();
        k.keys = vec!["anthropic".into()];
        assert!(k.validate().unwrap_err().to_string().contains("no provider keys"));
        let mut a = g.clone();
        a.app_port = Some(8000);
        assert!(a.validate().is_err());
        let mut m = g;
        m.gpu.as_mut().unwrap().max_minutes = 999;
        assert!(m.validate().is_err());
    }

    #[test]
    fn declared_secrets_go_by_name_only_and_are_redacted_from_output() {
        let t = "image = \"docker.io/library/python:3.12-slim\"\nnetwork = \"open\"\nsecrets = [\"HF_TOKEN\"]\n";
        let s: SandboxSpec = toml::from_str(t).unwrap();
        assert!(s.validate().is_ok());
        let a = podman_run_args("a", &s, Path::new("/c"), Path::new("/o"), None, "");
        let i = a.iter().position(|x| x == "HF_TOKEN").expect("secret passed by name");
        assert_eq!(a[i - 1], "-e");
        assert!(!a.iter().any(|x| x.starts_with("HF_TOKEN=")), "never a value on the command line");
        // No secrets declared: the args are as before.
        let plain: SandboxSpec = toml::from_str("image = \"docker.io/library/python:3.12-slim\"\nnetwork = \"open\"").unwrap();
        assert!(!podman_run_args("a", &plain, Path::new("/c"), Path::new("/o"), None, "").iter().any(|x| x == "HF_TOKEN"));
        // Only box-passable secrets; never on a GPU box.
        let mut bad = s.clone();
        bad.secrets = vec!["OPENROUTER_API_KEY".into()];
        assert!(bad.validate().unwrap_err().to_string().contains("not a secret a box may receive"));
        let mut g: SandboxSpec = toml::from_str("image = \"x\"\nnetwork = \"open\"\n[gpu]\ntypes = [\"NVIDIA RTX A4000\"]\nimage = \"runpod/pytorch:x\"\nmax_minutes = 20\nspend_cap_usd = 2.0\n").unwrap();
        g.secrets = vec!["HF_TOKEN".into()];
        assert!(g.validate().unwrap_err().to_string().contains("no secrets"));
        // Redaction (the value comes from the host; set here through the environment).
        std::env::set_var("HF_TOKEN", "hf_testvalue_0123456789abcdef");
        let r = redact_secrets(&s, ExecResult { code: Some(0), output: "token=hf_testvalue_0123456789abcdef ok".into(), truncated: false, timed_out: false });
        assert!(!r.output.contains("hf_testvalue_0123456789abcdef"), "{}", r.output);
        assert!(r.output.contains("[HF_TOKEN redacted]"));
        let r = redact_secrets(&plain, ExecResult { code: Some(0), output: "hf_testvalue_0123456789abcdef".into(), truncated: false, timed_out: false });
        assert_eq!(r.output, "hf_testvalue_0123456789abcdef", "undeclared: nothing to redact (and nothing was handed over)");
        std::env::remove_var("HF_TOKEN");
    }

    #[test]
    fn spec_defaults_and_validation() {
        let s: SandboxSpec = toml::from_str("").unwrap();
        assert_eq!(s.network, Network::None);
        assert_eq!(s.ttl_minutes, 30);
        assert!(s.validate().is_ok());
        let s: SandboxSpec = toml::from_str("app_port = 7860").unwrap();
        assert!(s.validate().is_err(), "app with no network is refused");
        let s: SandboxSpec = toml::from_str("app_port = 7860\nnetwork = \"open\"\nkeys = [\"gemini\"]").unwrap();
        assert!(s.validate().is_ok());
        let s: SandboxSpec = toml::from_str("keys = [\"nope\"]").unwrap();
        assert!(s.validate().is_err());
    }

    fn session(owner: BoxOwner, status: SessionStatus, started_at: i64, expires_at: i64) -> Session {
        Session {
            id: "t".into(),
            slug: "rea".into(),
            name: "REA".into(),
            runtime: RuntimeKind::Podman,
            isolated: true,
            status,
            started_at,
            expires_at,
            no_timer: owner != BoxOwner::Player,
            owner,
            shared_cache: false,
            app_url: None,
            host_port: None,
            spec: SandboxSpec::default(),
            error: None,
            play: autoplay::PlayInfo::default(),
        }
    }

    #[test]
    fn player_boxes_keep_their_timer_and_job_boxes_have_none() {
        let now = 1_000_000;
        // Manual play: the default 30 min, autoplay's 60, capped at 4 h.
        assert_eq!(expiry_for(BoxOwner::Player, SandboxSpec::default().ttl_minutes, now), now + 30 * 60_000);
        assert_eq!(expiry_for(BoxOwner::Player, 60, now), now + 60 * 60_000);
        assert_eq!(expiry_for(BoxOwner::Player, 10_000, now), now + MAX_TTL_MINUTES as i64 * 60_000);
        assert_eq!(expiry_for(BoxOwner::Player, 0, now), now + 60_000, "a zero ttl still gets a minute");
        // Miner and Gateway boxes: no timer at all.
        assert_eq!(expiry_for(BoxOwner::Miner, 30, now), 0);
        assert_eq!(expiry_for(BoxOwner::Gateway, 60, now), 0);
        let j = serde_json::to_value(session(BoxOwner::Miner, SessionStatus::Running, now, 0)).unwrap();
        assert_eq!(j["owner"], "miner");
        assert_eq!(j["no_timer"], true);
        assert_eq!(j["expires_at"], 0);
        let p = serde_json::to_value(session(BoxOwner::Player, SessionStatus::Running, now, now + 1)).unwrap();
        assert_eq!(p["owner"], "player");
        assert_eq!(p["no_timer"], false);
    }

    #[test]
    fn reaper_ejects_expired_player_boxes_and_orphaned_job_boxes_only() {
        let now = 10_000_000;
        // Player box: the timer decides, exactly as before.
        assert_eq!(reap_reason(&session(BoxOwner::Player, SessionStatus::Running, 0, now - 1), None, now), Some("timer ran out"));
        assert_eq!(reap_reason(&session(BoxOwner::Player, SessionStatus::Running, 0, now + 60_000), None, now), None);
        assert_eq!(reap_reason(&session(BoxOwner::Player, SessionStatus::Booting, 0, now - 1), None, now), None, "the timer starts once the box is up");
        // Job box: never on a timer, however old, while its job holds the lease.
        let old = session(BoxOwner::Miner, SessionStatus::Running, now - 48 * 3_600_000, 0);
        assert_eq!(reap_reason(&old, Some(true), now), None);
        // ...and ejected as soon as the lease is gone (job ended, failed or panicked).
        assert!(reap_reason(&old, Some(false), now).unwrap().contains("safety net"));
        assert!(reap_reason(&session(BoxOwner::Gateway, SessionStatus::Running, now, 0), Some(false), now).is_some());
        assert!(reap_reason(&session(BoxOwner::Miner, SessionStatus::Running, now, 0), None, now).is_some(), "a job box with no lease is an orphan");
        // A boot in progress is never raced; one orphaned long ago is cleaned up.
        assert_eq!(reap_reason(&session(BoxOwner::Miner, SessionStatus::Booting, now - 60_000, 0), Some(false), now), None);
        assert!(reap_reason(&session(BoxOwner::Miner, SessionStatus::Booting, now - ORPHAN_BOOT_GRACE_MS - 1, 0), Some(false), now).is_some());
        // Already on its way out.
        assert_eq!(reap_reason(&session(BoxOwner::Miner, SessionStatus::Ejecting, 0, 0), Some(false), now), None);
    }

    #[test]
    fn lease_tracks_its_job() {
        let lease = BoxLease::new();
        let w = lease.watch();
        let c = lease.clone();
        drop(lease);
        assert_eq!(w.strong_count(), 1, "a clone keeps the job alive");
        drop(c);
        assert_eq!(w.strong_count(), 0);
        // A panic that unwinds through the job drops its lease too.
        let lease = BoxLease::new();
        let w = lease.watch();
        let r = std::panic::catch_unwind(move || {
            let _held = lease;
            panic!("job blew up");
        });
        assert!(r.is_err());
        assert_eq!(w.strong_count(), 0);
    }

    #[test]
    fn shared_cache_mounts_gear_read_only_and_copies_small_files() {
        let t = std::env::temp_dir().join(format!("dos-share-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let f = t.join("files");
        for d in [".dos/gear/ghidra", ".dos/npm/_cacache", ".dos/home", ".dos/skills/x", "node_modules/a", "dist"] {
            std::fs::create_dir_all(f.join(d)).unwrap();
        }
        std::fs::write(f.join(".dos/env.sh"), "export X=1").unwrap();
        let dirs = vec![".dos".to_string(), "dist".into(), "node_modules".into(), "gone".into(), "../evil".into()];
        let (m, c) = shared_plan(&f, &dirs);
        let got: Vec<(String, ShareMode)> = m.iter().map(|x| (x.rel.clone(), x.mode)).collect();
        assert_eq!(
            got,
            vec![(".dos/gear".into(), ShareMode::ReadOnly), (".dos/npm".into(), ShareMode::Overlay), ("dist".into(), ShareMode::Overlay), ("node_modules".into(), ShareMode::Overlay)]
        );
        assert_eq!(c, vec![".dos/env.sh".to_string(), ".dos/home".into()], "small files copied, skills restaged, missing and unsafe paths skipped");
        let a = podman_run_args_shared("abc", &SandboxSpec::default(), Path::new("/w/c"), Path::new("/w/o"), None, "", &m);
        let s = a.join(" ");
        assert!(s.contains(&format!("{}:/cartridge/.dos/gear:ro", f.join(".dos/gear").display())), "{s}");
        assert!(s.contains(&format!("{}:/cartridge/node_modules:O", f.join("node_modules").display())), "{s}");
        // Shared mounts come after /cartridge so they sit on top of it.
        assert!(s.find("/cartridge:Z").unwrap() < s.find("/cartridge/.dos/gear").unwrap());
        assert_eq!(podman_run_args("abc", &SandboxSpec::default(), Path::new("/w/c"), Path::new("/w/o"), None, ""), podman_run_args_shared("abc", &SandboxSpec::default(), Path::new("/w/c"), Path::new("/w/o"), None, "", &[]));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn podman_args_lock_down_and_hide_keys() {
        let spec = SandboxSpec {
            command: Some("python app.py".into()),
            app_port: Some(7860),
            network: Network::Open,
            keys: vec!["anthropic".into()],
            ..Default::default()
        };
        let a = podman_run_args("abc", &spec, Path::new("/w/c"), Path::new("/w/o"), Some(41000), "/session/abc");
        let s = a.join(" ");
        assert!(s.contains("--cap-drop ALL"));
        assert!(s.contains("--security-opt no-new-privileges"));
        assert!(s.contains("--memory 4096m"));
        assert!(s.contains("-p 127.0.0.1:41000:7860"));
        assert!(s.contains("-e ANTHROPIC_API_KEY "), "key passed by name only");
        assert!(s.contains("DOS_BASE_PATH=/session/abc"));
        assert!(!s.contains("--network none"));
        assert!(s.ends_with("sh -c python app.py"));
        let off = podman_run_args("x", &SandboxSpec::default(), Path::new("/c"), Path::new("/o"), None, "");
        assert!(off.join(" ").contains("--network none"));
        assert!(off.join(" ").ends_with("sh -c sleep infinity"));
    }
}
