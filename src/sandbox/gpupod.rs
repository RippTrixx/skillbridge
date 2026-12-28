//! GPU LANE: a box whose recipe declares `[sandbox.gpu]` runs on a rented
//! GPU pod instead of a local container. Generic: the engine knows the pod
//! provider's API (RunPod REST v2) and nothing about any cartridge.
//!
//! Life of a GPU box:
//! 1. **Guard money first.** The recipe names GPU types (preference order), a
//!    hard stop (`max_minutes`) and a spend cap (`spend_cap_usd`). A type whose
//!    worst case (`$/h x max_minutes`) is over the cap, or over `max_usd_per_hr`,
//!    is never created. No type left: the box refuses to boot.
//! 2. **Create** the pod (`POST /v2/pods`). The pod is built to die on its own:
//!    its container command is `sleep <max_minutes>`, restarts `NEVER` with
//!    `terminateOnExit`, so at the hard stop the container exits and RunPod
//!    terminates the pod even if SkillBridge is gone. `stopAt` is set too.
//!    Its name carries the deadline (`sb-gpu-<box>-<unix deadline>`).
//! 3. **Sync**: the box's `/cartridge` copy goes up once (tar over the exec
//!    API), the recipe's pod install step runs, then before every command the
//!    host's `/out` goes up and after it `/out` comes back (files over
//!    `pull_max_mb` stay on the pod; the host gets a `<file>.remote.json`
//!    stub with size and sha256).
//! 4. **Run**: each command starts detached in the pod (`setsid`), is polled
//!    through the exec API (which caps one call at 25 s) and is killed at its
//!    time limit. Commands on one pod run one at a time.
//! 5. **Terminate, always**: on eject, on a boot error, on a failed ready
//!    wait, and when the lease is dropped without one (a background thread
//!    terminates it). A sweep terminates any `sb-gpu-*` pod past its deadline.
//!
//! The pod's network is the provider's: it cannot be sealed. A GPU recipe
//! must declare its network needs in the run config (`net_allow`), or the
//! miner refuses to mine in it (fail loud, like any box it can't seal).
//! Keys: `RUNPOD_API_KEY` (env, or the server key file); never logged, never
//! sent anywhere but the API host, never handed to the box.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const NAME_PREFIX: &str = "sb-gpu-";
/// The exec API stops a call after 25 s; polls stay well under it.
const POLL_WAIT_SECS: u32 = 15;
/// Values per exec call when uploading (the API takes 64 env vars of 16 KiB).
const PUT_VARS: usize = 56;
const PUT_CHARS: usize = 16_000;
/// Bytes read per exec call when downloading (stdout is capped at 1 MiB).
const GET_BYTES: usize = 600_000;
/// Margin after the hard stop before `stopAt` (the container exit comes first).
const STOP_AT_MARGIN_SECS: i64 = 120;

fn d_provider() -> String {
    "runpod".into()
}
fn d_cloud() -> String {
    "COMMUNITY".into()
}
fn d_disk() -> u32 {
    40
}
fn d_max_minutes() -> u32 {
    30
}
fn d_cap() -> f64 {
    2.0
}
fn d_pull_mb() -> u32 {
    8
}
fn d_ready_minutes() -> u32 {
    10
}

/// `[sandbox.gpu]` in workspace.toml (the box recipe).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuSpec {
    /// Pod provider. Only `runpod` today.
    #[serde(default = "d_provider")]
    pub provider: String,
    /// GPU type ids, tried in order until one has capacity.
    pub types: Vec<String>,
    /// `COMMUNITY` or `SECURE`.
    #[serde(default = "d_cloud")]
    pub cloud: String,
    /// The pod's image (needs `sh`, `tar`, `base64`, `setsid`).
    pub image: String,
    #[serde(default = "d_disk")]
    pub disk_gb: u32,
    /// Install step run in the pod after the cartridge is synced (cwd
    /// /cartridge). Unset: the box recipe's own `setup`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
    /// Hard stop: the pod terminates itself this long after it is created.
    #[serde(default = "d_max_minutes")]
    pub max_minutes: u32,
    /// GPU types dearer than this ($ per hour) are never created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_usd_per_hr: Option<f64>,
    /// Most one pod may cost (`$/h x max_minutes`); dearer types are skipped.
    #[serde(default = "d_cap")]
    pub spend_cap_usd: f64,
    /// Files in /out bigger than this stay on the pod (stub on the host).
    #[serde(default = "d_pull_mb")]
    pub pull_max_mb: u32,
    /// How long the pod may take to come up before it is terminated.
    #[serde(default = "d_ready_minutes")]
    pub ready_minutes: u32,
    /// Extra environment for commands on the pod (on top of the box's).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl GpuSpec {
    pub fn validate(&self) -> Result<(), String> {
        if self.provider != "runpod" {
            return Err(format!("unknown GPU provider `{}` in [sandbox.gpu] (only runpod)", self.provider));
        }
        if self.types.is_empty() || self.types.iter().any(|t| t.trim().is_empty()) {
            return Err("[sandbox.gpu] types must name at least one GPU type".into());
        }
        if !matches!(self.cloud.as_str(), "COMMUNITY" | "SECURE") {
            return Err("[sandbox.gpu] cloud must be COMMUNITY or SECURE".into());
        }
        if self.image.trim().is_empty() || self.image.contains(char::is_whitespace) {
            return Err("[sandbox.gpu] image is not valid".into());
        }
        if !(1..=240).contains(&self.max_minutes) {
            return Err("[sandbox.gpu] max_minutes must be between 1 and 240".into());
        }
        if !(1..=60).contains(&self.ready_minutes) || self.ready_minutes > self.max_minutes {
            return Err("[sandbox.gpu] ready_minutes must be between 1 and max_minutes".into());
        }
        if !(self.spend_cap_usd > 0.0 && self.spend_cap_usd <= 100.0) {
            return Err("[sandbox.gpu] spend_cap_usd must be above 0 and at most 100".into());
        }
        if !(10..=500).contains(&self.disk_gb) {
            return Err("[sandbox.gpu] disk_gb must be between 10 and 500".into());
        }
        if self.env.keys().any(|k| k.is_empty() || k.contains('=')) {
            return Err("[sandbox.gpu] env has a bad name".into());
        }
        Ok(())
    }

    /// Worst-case cost of one pod of a type that costs `usd_hr`.
    pub fn worst_case(&self, usd_hr: f64) -> f64 {
        usd_hr * self.max_minutes as f64 / 60.0
    }

    /// Whether a type at `usd_hr` may be created at all.
    pub fn affordable(&self, usd_hr: f64) -> bool {
        usd_hr > 0.0 && self.worst_case(usd_hr) <= self.spend_cap_usd + 1e-9 && self.max_usd_per_hr.is_none_or(|m| usd_hr <= m + 1e-9)
    }
}

// ------------------------------------------------------------------ API

#[derive(Debug, Clone, PartialEq)]
pub struct PodInfo {
    pub id: String,
    pub name: String,
    pub status: String,
    /// $ per hour, when the API says.
    pub cost: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecOut {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
    pub timed_out: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ApiErr {
    /// Try again later (container still starting, rate limit, 5xx).
    Retry(String),
    /// Not this GPU type (no capacity); another may work.
    Capacity(String),
    /// Give up (auth, bad request).
    Fatal(String),
}

impl std::fmt::Display for ApiErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiErr::Retry(m) => write!(f, "retry: {m}"),
            ApiErr::Capacity(m) => write!(f, "no capacity: {m}"),
            ApiErr::Fatal(m) => write!(f, "{m}"),
        }
    }
}

#[async_trait::async_trait]
pub trait PodApi: Send + Sync {
    /// $ per hour of `gpu` on `cloud`, from the provider's catalog.
    async fn price(&self, gpu: &str, cloud: &str) -> Result<Option<f64>, ApiErr>;
    async fn create(&self, body: &Value) -> Result<PodInfo, ApiErr>;
    async fn get(&self, id: &str) -> Result<PodInfo, ApiErr>;
    async fn exec(&self, id: &str, argv: &[String], env: &BTreeMap<String, String>, timeout_secs: u32) -> Result<ExecOut, ApiErr>;
    async fn terminate(&self, id: &str) -> Result<(), ApiErr>;
    async fn list(&self) -> Result<Vec<PodInfo>, ApiErr>;
}

/// RunPod REST v2 (`https://api.runpod.io/v2`).
pub struct RunPod {
    base: String,
    key: String,
    http: reqwest::Client,
}

pub const KEY_VAR: &str = "RUNPOD_API_KEY";
pub const BASE_VAR: &str = "SKILLBRIDGE_RUNPOD_API";

impl RunPod {
    /// From `RUNPOD_API_KEY` (keys.env, the environment or /etc/skillbridge/env;
    /// `secrets::host_key`) and an optional
    /// `SKILLBRIDGE_RUNPOD_API` base URL. None: no key.
    pub fn from_env() -> Option<Self> {
        let key = crate::secrets::host_key(KEY_VAR)?;
        let base = std::env::var(BASE_VAR).ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "https://api.runpod.io".into());
        Some(Self::new(&base, &key))
    }

    pub fn new(base: &str, key: &str) -> Self {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(60)).build().unwrap_or_default();
        Self { base: base.trim_end_matches('/').to_string(), key: key.to_string(), http }
    }

    async fn call(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<(u16, Value), ApiErr> {
        let mut rq = self.http.request(method, format!("{}{path}", self.base)).bearer_auth(&self.key);
        if let Some(b) = body {
            rq = rq.json(b);
        }
        let r = rq.send().await.map_err(|e| ApiErr::Retry(format!("request failed: {}", e.without_url())))?;
        let code = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if (200..300).contains(&code) {
            return Ok((code, v));
        }
        // Never echo request headers; the body is the API's own message.
        let msg = format!("HTTP {code}: {}", text.chars().take(300).collect::<String>());
        Err(match code {
            401 | 403 | 404 | 422 => ApiErr::Fatal(msg),
            409 | 425 | 429 | 500..=599 => ApiErr::Retry(msg),
            400 if text.to_lowercase().contains("capacity") || text.to_lowercase().contains("no gpu") || text.to_lowercase().contains("not available") => ApiErr::Capacity(msg),
            _ => ApiErr::Fatal(msg),
        })
    }
}

fn pod_info(v: &Value) -> PodInfo {
    PodInfo {
        id: v["id"].as_str().unwrap_or_default().to_string(),
        name: v["name"].as_str().unwrap_or_default().to_string(),
        status: v["status"].as_str().unwrap_or_default().to_string(),
        cost: v["cost"].as_f64(),
    }
}

#[async_trait::async_trait]
impl PodApi for RunPod {
    async fn price(&self, gpu: &str, cloud: &str) -> Result<Option<f64>, ApiErr> {
        let (_, v) = self.call(reqwest::Method::GET, "/v2/catalog/gpus", None).await?;
        let k = cloud.to_lowercase();
        Ok(v["gpus"].as_array().and_then(|a| a.iter().find(|g| g["id"].as_str() == Some(gpu))).and_then(|g| {
            let can = g["maxCount"][&k].as_u64().unwrap_or(1) > 0;
            g["price"][&k].as_f64().filter(|_| can)
        }))
    }
    async fn create(&self, body: &Value) -> Result<PodInfo, ApiErr> {
        let (code, v) = self.call(reqwest::Method::POST, "/v2/pods", Some(body)).await?;
        if code == 202 {
            // Queued for capacity: not a pod we can use now. We never ask
            // for a queue, so treat it as no capacity and cancel nothing.
            return Err(ApiErr::Capacity("the pod was queued".into()));
        }
        Ok(pod_info(&v))
    }
    async fn get(&self, id: &str) -> Result<PodInfo, ApiErr> {
        self.call(reqwest::Method::GET, &format!("/v2/pods/{id}"), None).await.map(|(_, v)| pod_info(&v))
    }
    async fn exec(&self, id: &str, argv: &[String], env: &BTreeMap<String, String>, timeout_secs: u32) -> Result<ExecOut, ApiErr> {
        let body = json!({"command": argv, "timeoutSeconds": timeout_secs.clamp(1, 25), "cwd": "/", "env": env});
        let (_, v) = self.call(reqwest::Method::POST, &format!("/v2/pods/{id}/exec"), Some(&body)).await?;
        Ok(ExecOut {
            stdout: v["stdout"].as_str().unwrap_or_default().to_string(),
            stderr: v["stderr"].as_str().unwrap_or_default().to_string(),
            code: v["exitCode"].as_i64().map(|c| c as i32),
            timed_out: v["timedOut"].as_bool().unwrap_or(false),
        })
    }
    async fn terminate(&self, id: &str) -> Result<(), ApiErr> {
        match self.call(reqwest::Method::DELETE, &format!("/v2/pods/{id}"), None).await {
            Ok(_) => Ok(()),
            // Already gone counts as terminated.
            Err(ApiErr::Fatal(m)) if m.starts_with("HTTP 404") => Ok(()),
            Err(e) => Err(e),
        }
    }
    async fn list(&self) -> Result<Vec<PodInfo>, ApiErr> {
        let mut out = vec![];
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let path = match &cursor {
                Some(c) => format!("/v2/pods?cursor={c}"),
                None => "/v2/pods".to_string(),
            };
            let (_, v) = self.call(reqwest::Method::GET, &path, None).await?;
            out.extend(v["pods"].as_array().into_iter().flatten().map(pod_info));
            cursor = v["pagination"]["nextCursor"].as_str().map(str::to_string);
            if !v["pagination"]["hasNextPage"].as_bool().unwrap_or(false) || cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }
}

// ------------------------------------------------------------------ pure parts

/// `sb-gpu-<box id>-<unix deadline>`.
pub fn pod_name(box_id: &str, deadline_secs: i64) -> String {
    let id: String = box_id.chars().filter(|c| c.is_ascii_alphanumeric()).take(24).collect();
    format!("{NAME_PREFIX}{id}-{deadline_secs}")
}

/// The deadline a SkillBridge pod's name carries. None: not one of ours.
pub fn name_deadline(name: &str) -> Option<i64> {
    name.strip_prefix(NAME_PREFIX)?.rsplit_once('-')?.1.parse().ok()
}

/// RFC 3339 (UTC) for unix seconds.
pub fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// The create body. The container only sleeps until the hard stop, then
/// exits; restarts NEVER + terminateOnExit make RunPod terminate the pod.
pub fn create_body(spec: &GpuSpec, gpu: &str, name: &str, now_secs: i64) -> Value {
    let max = spec.max_minutes as i64 * 60;
    json!({
        "name": name,
        "image": spec.image,
        "cloud": spec.cloud,
        "gpu": {"id": gpu, "count": 1},
        "disk": spec.disk_gb,
        "env": {"SB_DEADLINE": (now_secs + max).to_string()},
        "entrypoint": ["sh", "-c"],
        "cmd": [format!("mkdir -p /cartridge /out /tmp/sb; sleep {max}")],
        "ports": [],
        "restarts": {"policy": "NEVER", "terminateOnExit": true},
        "stopAt": rfc3339(now_secs + max + STOP_AT_MARGIN_SECS),
    })
}

/// Upload plan: base64 split into exec calls of env vars.
pub fn put_calls(bytes: &[u8]) -> Vec<BTreeMap<String, String>> {
    use base64::Engine as _;
    let b = base64::engine::general_purpose::STANDARD.encode(bytes);
    let chunks: Vec<&str> = b.as_bytes().chunks(PUT_CHARS).map(|c| std::str::from_utf8(c).unwrap_or_default()).collect();
    if chunks.is_empty() {
        return vec![BTreeMap::new()];
    }
    chunks
        .chunks(PUT_VARS)
        .map(|group| group.iter().enumerate().map(|(i, c)| (format!("SB_C{i:02}"), c.to_string())).collect())
        .collect()
}

/// The command appending one upload call's vars to `part`.
pub fn put_script(n_vars: usize, part: &str) -> String {
    let vars: String = (0..n_vars).map(|i| format!("\"$SB_C{i:02}\"")).collect::<Vec<_>>().join(" ");
    if n_vars == 0 {
        return format!("mkdir -p \"$(dirname '{part}')\" && : >> '{part}'");
    }
    format!("mkdir -p \"$(dirname '{part}')\" && printf %s {vars} | base64 -d >> '{part}'")
}

/// Start a command detached (its own session, so a kill stops all of it).
pub fn start_script(n: u64, cwd: &str) -> String {
    format!(
        "mkdir -p /tmp/sb && rm -f /tmp/sb/{n}.rc && cd '{cwd}' && setsid sh -c 'echo $$ > /tmp/sb/{n}.pid; sh -c \"$SB_CMD\" > /tmp/sb/{n}.log 2>&1; echo $? > /tmp/sb/{n}.rc.tmp; mv /tmp/sb/{n}.rc.tmp /tmp/sb/{n}.rc' < /dev/null > /dev/null 2>&1 & echo started"
    )
}

/// Wait up to `wait` s inside the pod for the command's exit code.
pub fn poll_script(n: u64, wait: u32) -> String {
    format!("i=0; while [ ! -f /tmp/sb/{n}.rc ] && [ $i -lt {wait} ]; do sleep 1; i=$((i+1)); done; [ -f /tmp/sb/{n}.rc ] && echo \"rc=$(cat /tmp/sb/{n}.rc)\" || echo running")
}

pub fn kill_script(n: u64) -> String {
    format!("p=$(cat /tmp/sb/{n}.pid 2>/dev/null); [ -n \"$p\" ] && {{ kill -TERM -\"$p\" 2>/dev/null; sleep 2; kill -KILL -\"$p\" 2>/dev/null; }}; echo killed")
}

pub fn log_script(n: u64, max: usize) -> String {
    format!("tail -c {max} /tmp/sb/{n}.log 2>/dev/null; true")
}

/// Pack /out on the pod: small files into a tarball, big ones listed with
/// size and sha256 (stay on the pod).
pub fn pack_out_script(max_bytes: u64) -> String {
    format!(
        "set -e; mkdir -p /out /tmp/sb; cd /out; find . -type f -size +{k}k -printf '%s\\t%p\\n' | while IFS=\"$(printf '\\t')\" read -r s p; do printf '%s\\t%s\\t%s\\n' \"$s\" \"$(sha256sum \"$p\" | cut -d' ' -f1)\" \"$p\"; done > /tmp/sb/big.tsv; find . -type f -size -{k1}k -print0 > /tmp/sb/small.lst; find . -type d -empty -print0 >> /tmp/sb/small.lst; tar -czf /tmp/sb/out.tgz --null -T /tmp/sb/small.lst; stat -c %s /tmp/sb/out.tgz",
        k = max_bytes / 1024,
        k1 = max_bytes / 1024 + 1
    )
}

/// Stub text for a file left on the pod.
pub fn stub_json(size: u64, sha: &str, path: &str) -> String {
    json!({"skillbridge_gpu_lane": "file kept on the GPU pod (too big to copy back)", "path": path, "bytes": size, "sha256": sha}).to_string()
}

pub const STUB_SUFFIX: &str = ".remote.json";

// ------------------------------------------------------------------ the lease

/// A live pod. Terminated on `terminate`, or by a background thread when
/// dropped without one.
pub struct PodLease {
    api: Arc<dyn PodApi>,
    pub id: String,
    pub name: String,
    pub gpu: String,
    pub usd_hr: f64,
    pub deadline_secs: i64,
    pub spec: GpuSpec,
    started: std::time::Instant,
    done: AtomicBool,
    seq: AtomicU64,
    /// One command (with its /out sync) at a time.
    pub lock: tokio::sync::Mutex<()>,
    /// Paths (relative to /out) the last pull put on the host.
    pub synced: Mutex<Vec<String>>,
    poll_every: Duration,
}

impl PodLease {
    pub fn spent_usd(&self) -> f64 {
        self.usd_hr * self.started.elapsed().as_secs_f64() / 3600.0
    }

    pub fn terminated(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    pub fn past_deadline(&self) -> bool {
        now_secs() >= self.deadline_secs
    }

    /// Terminate (idempotent, retried). Returns the estimated spend.
    pub async fn terminate(&self) -> Result<f64, String> {
        if self.done.load(Ordering::SeqCst) {
            return Ok(self.spent_usd());
        }
        let mut last = String::new();
        for i in 0..5u64 {
            match self.api.terminate(&self.id).await {
                Ok(()) => {
                    self.done.store(true, Ordering::SeqCst);
                    return Ok(self.spent_usd());
                }
                Err(e) => last = e.to_string(),
            }
            tokio::time::sleep(self.poll_every * (i as u32 + 1)).await;
        }
        Err(format!("couldn't terminate GPU pod {} ({last}); it terminates itself at its hard stop", self.id))
    }

    fn next(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    async fn sh(&self, script: &str, env: &BTreeMap<String, String>, wait: u32) -> Result<ExecOut, ApiErr> {
        let argv = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
        let mut tries = 0;
        loop {
            match self.api.exec(&self.id, &argv, env, wait + 5).await {
                Err(ApiErr::Retry(_)) if tries < 6 => {
                    tries += 1;
                    tokio::time::sleep(self.poll_every * tries).await;
                }
                r => return r,
            }
        }
    }

    /// Upload `bytes` to `path` on the pod.
    pub async fn put(&self, path: &str, bytes: &[u8]) -> Result<(), String> {
        let part = format!("{path}.part");
        self.sh(&format!("rm -f '{part}'"), &BTreeMap::new(), 5).await.map_err(|e| e.to_string())?;
        for env in put_calls(bytes) {
            let r = self.sh(&put_script(env.len(), &part), &env, 20).await.map_err(|e| e.to_string())?;
            if r.code != Some(0) {
                return Err(format!("upload to the pod failed: {}", r.stderr.chars().take(200).collect::<String>()));
            }
        }
        let r = self.sh(&format!("mv '{part}' '{path}'"), &BTreeMap::new(), 5).await.map_err(|e| e.to_string())?;
        if r.code != Some(0) {
            return Err("upload to the pod failed (rename)".into());
        }
        Ok(())
    }

    /// Download `path` (of `size` bytes) from the pod.
    pub async fn get(&self, path: &str, size: u64) -> Result<Vec<u8>, String> {
        use base64::Engine as _;
        let mut out = Vec::with_capacity(size as usize);
        let mut i = 0u64;
        while (out.len() as u64) < size {
            let r = self.sh(&format!("dd if='{path}' bs={GET_BYTES} skip={i} count=1 2>/dev/null | base64 -w0"), &BTreeMap::new(), 20).await.map_err(|e| e.to_string())?;
            let chunk = base64::engine::general_purpose::STANDARD.decode(r.stdout.trim()).map_err(|e| format!("download from the pod failed: {e}"))?;
            if chunk.is_empty() {
                break;
            }
            out.extend(chunk);
            i += 1;
        }
        if out.len() as u64 != size {
            return Err(format!("download from the pod was short ({} of {size} bytes)", out.len()));
        }
        Ok(out)
    }

    /// Run `command` on the pod (cwd `cwd`, env `env`), up to `secs` s.
    pub async fn run(&self, command: &str, cwd: &str, env: &BTreeMap<String, String>, secs: u64, max_out: usize) -> Result<(ExecOut, bool), String> {
        let n = self.next();
        let mut env = env.clone();
        // A long command goes up as a file (one env value holds 16 KiB).
        if command.len() > PUT_CHARS {
            self.put(&format!("/tmp/sb/{n}.sh"), command.as_bytes()).await?;
            env.insert("SB_CMD".into(), format!(". /tmp/sb/{n}.sh"));
        } else {
            env.insert("SB_CMD".into(), command.to_string());
        }
        let r = self.sh(&start_script(n, cwd), &env, 10).await.map_err(|e| e.to_string())?;
        if !r.stdout.contains("started") {
            return Err(format!("the command didn't start on the pod: {}", r.stderr.chars().take(200).collect::<String>()));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        let mut code = None;
        let mut timed_out = false;
        loop {
            if tokio::time::Instant::now() >= deadline || self.past_deadline() {
                timed_out = true;
                let _ = self.sh(&kill_script(n), &BTreeMap::new(), 10).await;
                break;
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs().clamp(1, POLL_WAIT_SECS as u64) as u32;
            match self.sh(&poll_script(n, left), &BTreeMap::new(), left).await {
                Ok(p) => {
                    if let Some(rc) = p.stdout.lines().find_map(|l| l.trim().strip_prefix("rc=")) {
                        code = rc.trim().parse().ok();
                        break;
                    }
                }
                Err(ApiErr::Fatal(m)) => return Err(m),
                Err(_) => {}
            }
            tokio::time::sleep(self.poll_every).await;
        }
        let log = self.sh(&log_script(n, max_out + 1), &BTreeMap::new(), 10).await.map(|r| r.stdout).unwrap_or_default();
        let truncated = log.len() > max_out;
        Ok((ExecOut { stdout: log, stderr: String::new(), code, timed_out }, truncated))
    }

    /// Host dir -> pod dir (tarball; `clear` empties the pod dir first).
    pub async fn push_dir(&self, host: &Path, pod: &str, clear: bool, exclude_suffix: &str) -> Result<(), String> {
        let mut c = tokio::process::Command::new("tar");
        c.arg("-C").arg(host).arg("-czf").arg("-");
        if !exclude_suffix.is_empty() {
            c.arg(format!("--exclude=*{exclude_suffix}"));
        }
        c.arg(".");
        let o = c.output().await.map_err(|e| format!("tar: {e}"))?;
        if !o.status.success() {
            return Err(format!("tar: {}", String::from_utf8_lossy(&o.stderr).trim()));
        }
        self.put("/tmp/sb/push.tgz", &o.stdout).await?;
        let wipe = if clear { format!("find '{pod}' -mindepth 1 -delete 2>/dev/null; ") } else { String::new() };
        let r = self.sh(&format!("mkdir -p '{pod}' && {wipe}tar -xzf /tmp/sb/push.tgz -C '{pod}' && rm -f /tmp/sb/push.tgz"), &BTreeMap::new(), 20).await.map_err(|e| e.to_string())?;
        if r.code != Some(0) {
            return Err(format!("unpacking on the pod failed: {}", r.stderr.chars().take(200).collect::<String>()));
        }
        Ok(())
    }

    /// Host `/out` -> pod `/out`: files the host removed since the last pull
    /// are removed on the pod; stubs never go up (their files stay).
    pub async fn push_out(&self, host_out: &Path) -> Result<(), String> {
        let now: Vec<String> = list_files(host_out);
        let gone: Vec<String> = {
            let s = self.synced.lock().unwrap();
            s.iter().filter(|p| !now.contains(p)).cloned().collect()
        };
        for chunk in gone.chunks(200) {
            let list: String = chunk.iter().map(|p| format!("'{}' ", p.replace('\'', "'\\''"))).collect();
            let _ = self.sh(&format!("cd /out && rm -rf -- {list}"), &BTreeMap::new(), 10).await;
        }
        self.push_dir(host_out, "/out", false, STUB_SUFFIX).await
    }

    /// Pod `/out` -> host `/out` (replaces the host copy).
    pub async fn pull_out(&self, host_out: &Path) -> Result<(), String> {
        let max = self.spec.pull_max_mb as u64 * 1024 * 1024;
        let r = self.sh(&pack_out_script(max), &BTreeMap::new(), 20).await.map_err(|e| e.to_string())?;
        let size: u64 = r.stdout.trim().lines().last().and_then(|l| l.trim().parse().ok()).ok_or_else(|| format!("packing /out on the pod failed: {}", r.stderr.chars().take(200).collect::<String>()))?;
        let tgz = self.get("/tmp/sb/out.tgz", size).await?;
        let big = self.sh("cat /tmp/sb/big.tsv", &BTreeMap::new(), 5).await.map(|r| r.stdout).unwrap_or_default();
        let _ = std::fs::remove_dir_all(host_out);
        std::fs::create_dir_all(host_out).map_err(|e| e.to_string())?;
        let mut c = tokio::process::Command::new("tar");
        c.arg("-C").arg(host_out).arg("-xzf").arg("-").stdin(std::process::Stdio::piped());
        let mut child = c.spawn().map_err(|e| format!("tar: {e}"))?;
        {
            use tokio::io::AsyncWriteExt;
            let mut si = child.stdin.take().ok_or("tar stdin")?;
            si.write_all(&tgz).await.map_err(|e| e.to_string())?;
        }
        let st = child.wait().await.map_err(|e| e.to_string())?;
        if !st.success() {
            return Err("unpacking /out from the pod failed".into());
        }
        for line in big.lines() {
            let mut f = line.splitn(3, '\t');
            let (Some(s), Some(sha), Some(p)) = (f.next(), f.next(), f.next()) else { continue };
            let rel = p.trim_start_matches("./");
            if rel.contains("..") {
                continue;
            }
            let dst = host_out.join(format!("{rel}{STUB_SUFFIX}"));
            if let Some(d) = dst.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(dst, stub_json(s.parse().unwrap_or(0), sha, rel));
        }
        *self.synced.lock().unwrap() = list_files(host_out);
        Ok(())
    }
}

impl Drop for PodLease {
    fn drop(&mut self) {
        if self.done.load(Ordering::SeqCst) {
            return;
        }
        // Never leave a pod running because its owner went away.
        let api = self.api.clone();
        let id = self.id.clone();
        let _ = std::thread::Builder::new().name("sb-gpu-terminate".into()).spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                rt.block_on(async {
                    for i in 0..5u64 {
                        if api.terminate(&id).await.is_ok() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_secs(2 * (i + 1))).await;
                    }
                });
            }
        });
    }
}

/// Relative paths of the files under `dir` (sorted).
pub fn list_files(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, d: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                walk(base, &p, out);
            } else if let Ok(r) = p.strip_prefix(base) {
                let r = r.display().to_string();
                out.push(r.strip_suffix(STUB_SUFFIX).map(str::to_string).unwrap_or(r));
            }
        }
    }
    let mut v = vec![];
    walk(dir, dir, &mut v);
    v.sort();
    v.dedup();
    v
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Terminate every SkillBridge pod past its deadline. Returns their ids.
pub async fn reap_stale(api: &dyn PodApi, now: i64) -> Vec<String> {
    let Ok(pods) = api.list().await else { return vec![] };
    let mut out = vec![];
    for p in pods {
        if p.status == "TERMINATED" {
            continue;
        }
        if name_deadline(&p.name).is_some_and(|d| d <= now) && api.terminate(&p.id).await.is_ok() {
            out.push(p.id);
        }
    }
    out
}

/// Create a pod for box `box_id` and wait until it answers. On any failure
/// after the create, the pod is terminated before this returns.
pub async fn launch(api: Arc<dyn PodApi>, spec: &GpuSpec, box_id: &str, poll_every: Duration, log: &(dyn Fn(String) + Send + Sync)) -> Result<Arc<PodLease>, String> {
    spec.validate()?;
    let now = now_secs();
    let reaped = reap_stale(api.as_ref(), now).await;
    if !reaped.is_empty() {
        log(format!("GPU lane: terminated {} stale pod(s) past their hard stop", reaped.len()));
    }
    let mut tried = vec![];
    for gpu in &spec.types {
        let price = match api.price(gpu, &spec.cloud).await {
            Ok(Some(p)) => p,
            Ok(None) => {
                tried.push(format!("{gpu}: not offered on {}", spec.cloud));
                continue;
            }
            Err(e) => {
                tried.push(format!("{gpu}: {e}"));
                continue;
            }
        };
        if !spec.affordable(price) {
            tried.push(format!("{gpu}: ${price:.2}/h, worst case ${:.2} over the cap ${:.2}", spec.worst_case(price), spec.spend_cap_usd));
            continue;
        }
        let deadline = now + spec.max_minutes as i64 * 60;
        let name = pod_name(box_id, deadline);
        let pod = match api.create(&create_body(spec, gpu, &name, now)).await {
            Ok(p) => p,
            Err(ApiErr::Fatal(m)) => return Err(format!("GPU pod create refused: {m}")),
            Err(e) => {
                tried.push(format!("{gpu}: {e}"));
                continue;
            }
        };
        let lease = Arc::new(PodLease {
            api: api.clone(),
            id: pod.id.clone(),
            name,
            gpu: gpu.clone(),
            usd_hr: pod.cost.unwrap_or(price),
            deadline_secs: deadline,
            spec: spec.clone(),
            started: std::time::Instant::now(),
            done: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            lock: tokio::sync::Mutex::new(()),
            synced: Mutex::new(vec![]),
            poll_every,
        });
        log(format!("GPU lane: pod {} ({gpu}, ${:.2}/h, hard stop in {} min) created", lease.id, lease.usd_hr, spec.max_minutes));
        match wait_ready(&lease, spec.ready_minutes).await {
            Ok(()) => return Ok(lease),
            Err(e) => {
                let spent = lease.terminate().await;
                log(format!("GPU lane: pod {} never came up ({e}); terminated ({})", lease.id, spent.map(|s| format!("~${s:.3}")).unwrap_or_else(|x| x)));
                return Err(format!("the GPU pod never came up: {e}"));
            }
        }
    }
    Err(format!("no GPU pod could be created: {}", tried.join("; ")))
}

async fn wait_ready(lease: &PodLease, minutes: u32) -> Result<(), String> {
    let until = tokio::time::Instant::now() + Duration::from_secs(minutes as u64 * 60);
    let mut last = String::new();
    while tokio::time::Instant::now() < until {
        match lease.api.get(&lease.id).await {
            Ok(p) if matches!(p.status.as_str(), "EXITED" | "ERROR" | "TERMINATED") => return Err(format!("pod status {}", p.status)),
            Ok(p) if p.status == "RUNNING" => match lease.api.exec(&lease.id, &["sh".into(), "-c".into(), "mkdir -p /cartridge /out /tmp/sb && echo sb-ready".into()], &BTreeMap::new(), 10).await {
                Ok(r) if r.stdout.contains("sb-ready") => return Ok(()),
                Ok(r) => last = format!("exec answered {:?}", r.code),
                Err(e) => last = e.to_string(),
            },
            Ok(p) => last = format!("status {}", p.status),
            Err(ApiErr::Fatal(m)) => return Err(m),
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(lease.poll_every).await;
    }
    Err(format!("not ready after {minutes} min ({last})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as M;

    #[derive(Default)]
    struct Fake {
        prices: BTreeMap<String, f64>,
        no_capacity: Vec<String>,
        never_ready: bool,
        hang: bool,
        created: M<Vec<Value>>,
        terminated: M<Vec<String>>,
        execs: M<Vec<String>>,
        pods: M<Vec<PodInfo>>,
    }

    #[async_trait::async_trait]
    impl PodApi for Fake {
        async fn price(&self, gpu: &str, _cloud: &str) -> Result<Option<f64>, ApiErr> {
            Ok(self.prices.get(gpu).copied())
        }
        async fn create(&self, body: &Value) -> Result<PodInfo, ApiErr> {
            let gpu = body["gpu"]["id"].as_str().unwrap().to_string();
            if self.no_capacity.contains(&gpu) {
                return Err(ApiErr::Capacity("none".into()));
            }
            self.created.lock().unwrap().push(body.clone());
            Ok(PodInfo { id: format!("pod{}", self.created.lock().unwrap().len()), name: body["name"].as_str().unwrap().into(), status: "PROVISIONING".into(), cost: self.prices.get(&gpu).copied() })
        }
        async fn get(&self, id: &str) -> Result<PodInfo, ApiErr> {
            Ok(PodInfo { id: id.into(), name: String::new(), status: if self.never_ready { "STARTING".into() } else { "RUNNING".into() }, cost: None })
        }
        async fn exec(&self, _id: &str, argv: &[String], _env: &BTreeMap<String, String>, _t: u32) -> Result<ExecOut, ApiErr> {
            let s = argv.last().cloned().unwrap_or_default();
            self.execs.lock().unwrap().push(s.clone());
            let out = if s.contains("sb-ready") {
                "sb-ready".into()
            } else if s.contains("setsid") {
                "started".into()
            } else if s.contains(".rc ]") {
                if self.hang { "running".into() } else { "rc=3".into() }
            } else if s.starts_with("tail -c") {
                "hello".into()
            } else {
                String::new()
            };
            Ok(ExecOut { stdout: out, stderr: String::new(), code: Some(0), timed_out: false })
        }
        async fn terminate(&self, id: &str) -> Result<(), ApiErr> {
            self.terminated.lock().unwrap().push(id.into());
            Ok(())
        }
        async fn list(&self) -> Result<Vec<PodInfo>, ApiErr> {
            Ok(self.pods.lock().unwrap().clone())
        }
    }

    fn spec() -> GpuSpec {
        toml::from_str::<GpuSpec>("types = [\"A\", \"B\", \"C\"]\nimage = \"img:1\"\nmax_minutes = 20\nspend_cap_usd = 2.0\nmax_usd_per_hr = 1.0\nready_minutes = 1").unwrap()
    }

    fn quiet() -> impl Fn(String) + Send + Sync {
        |_s: String| {}
    }

    #[test]
    fn gpu_spec_parses_with_defaults_and_validates() {
        let s = spec();
        assert_eq!((s.provider.as_str(), s.cloud.as_str(), s.disk_gb, s.pull_max_mb), ("runpod", "COMMUNITY", 40, 8));
        assert!(s.validate().is_ok());
        let mut bad = s.clone();
        bad.provider = "other".into();
        assert!(bad.validate().is_err());
        let mut bad = s.clone();
        bad.max_minutes = 0;
        assert!(bad.validate().is_err());
        let mut bad = s.clone();
        bad.types.clear();
        assert!(bad.validate().is_err());
        let mut bad = s;
        bad.spend_cap_usd = 0.0;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn money_guard_uses_the_worst_case() {
        let s = spec();
        assert!(s.affordable(0.5));
        assert!(!s.affordable(1.2)); // over max_usd_per_hr
        let mut t = s.clone();
        t.max_usd_per_hr = None;
        t.max_minutes = 120;
        assert!(t.affordable(1.0)); // 2.00 worst case == cap
        assert!(!t.affordable(1.1)); // 2.20 > cap
        assert!(!t.affordable(0.0));
    }

    #[test]
    fn the_pod_is_built_to_terminate_itself() {
        let s = spec();
        let b = create_body(&s, "A", &pod_name("box-1", 1_000_000 + 1200), 1_000_000);
        assert_eq!(b["restarts"]["policy"], "NEVER");
        assert_eq!(b["restarts"]["terminateOnExit"], true);
        assert_eq!(b["cmd"][0], "mkdir -p /cartridge /out /tmp/sb; sleep 1200");
        assert_eq!(b["stopAt"], rfc3339(1_000_000 + 1200 + 120));
        assert_eq!(b["gpu"]["count"], 1);
        assert_eq!(name_deadline(b["name"].as_str().unwrap()), Some(1_001_200));
        assert_eq!(name_deadline("my-own-pod"), None);
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_797_529_622), "2026-12-17T17:47:02Z");
        assert!(!b.to_string().contains("API_KEY"));
    }

    #[test]
    fn uploads_are_split_into_calls_the_api_accepts() {
        let calls = put_calls(&vec![7u8; 1_500_000]);
        assert!(calls.len() >= 2);
        for c in &calls {
            assert!(c.len() <= 64 && c.values().all(|v| v.len() <= 16_384));
        }
        assert_eq!(calls.iter().map(|c| c.values().map(|v| v.len()).sum::<usize>()).sum::<usize>(), 2_000_000);
        assert_eq!(put_calls(b"").len(), 1);
        assert!(put_script(2, "/tmp/sb/x.part").contains("printf %s \"$SB_C00\" \"$SB_C01\" | base64 -d >> '/tmp/sb/x.part'"));
    }

    #[tokio::test]
    async fn launch_skips_unaffordable_and_full_types_and_never_creates_over_the_cap() {
        let mut f = Fake::default();
        f.prices.insert("A".into(), 3.0); // over max_usd_per_hr
        f.prices.insert("B".into(), 0.2); // no capacity
        f.prices.insert("C".into(), 0.3);
        f.no_capacity.push("B".into());
        let f = Arc::new(f);
        let l = launch(f.clone(), &spec(), "box1", Duration::from_millis(1), &quiet()).await.unwrap();
        assert_eq!(l.gpu, "C");
        assert_eq!(f.created.lock().unwrap().len(), 1);
        l.terminate().await.unwrap();
        assert_eq!(f.terminated.lock().unwrap().as_slice(), ["pod1"]);

        let mut g = Fake::default();
        g.prices.insert("A".into(), 9.0);
        let g = Arc::new(g);
        let e = launch(g.clone(), &spec(), "box2", Duration::from_millis(1), &quiet()).await.err().unwrap();
        assert!(e.contains("no GPU pod could be created"), "{e}");
        assert!(g.created.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_pod_that_never_comes_up_is_terminated() {
        let mut f = Fake { never_ready: true, ..Default::default() };
        f.prices.insert("A".into(), 0.2);
        let f = Arc::new(f);
        let mut s = spec();
        s.ready_minutes = 1;
        // Shorten the wait: a ready wait of 0 polls just once.
        let lease_err = tokio::time::timeout(Duration::from_secs(5), async {
            let l = Arc::new(PodLease {
                api: f.clone(),
                id: "podX".into(),
                name: pod_name("b", now_secs() + 60),
                gpu: "A".into(),
                usd_hr: 0.2,
                deadline_secs: now_secs() + 60,
                spec: s.clone(),
                started: std::time::Instant::now(),
                done: AtomicBool::new(false),
                seq: AtomicU64::new(0),
                lock: tokio::sync::Mutex::new(()),
                synced: Mutex::new(vec![]),
                poll_every: Duration::from_millis(1),
            });
            let r = wait_ready(&l, 0).await;
            assert!(r.is_err());
            l.terminate().await.unwrap();
        })
        .await;
        assert!(lease_err.is_ok());
        assert_eq!(f.terminated.lock().unwrap().as_slice(), ["podX"]);
    }

    #[tokio::test]
    async fn a_command_past_its_limit_is_killed_and_the_pod_still_terminates() {
        let mut f = Fake { hang: true, ..Default::default() };
        f.prices.insert("A".into(), 0.2);
        let f = Arc::new(f);
        let l = launch(f.clone(), &spec(), "box3", Duration::from_millis(1), &quiet()).await.unwrap();
        let (r, _) = l.run("python big.py", "/cartridge", &BTreeMap::new(), 1, 1000).await.unwrap();
        assert!(r.timed_out && r.code.is_none());
        assert!(f.execs.lock().unwrap().iter().any(|s| s.contains("kill -TERM")));
        drop(l); // dropped without terminate: a background thread terminates it
        for _ in 0..100 {
            if !f.terminated.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(f.terminated.lock().unwrap().as_slice(), ["pod1"]);
    }

    #[tokio::test]
    async fn a_finished_command_reports_its_exit_code_and_output() {
        let mut f = Fake::default();
        f.prices.insert("A".into(), 0.2);
        let f = Arc::new(f);
        let l = launch(f.clone(), &spec(), "box4", Duration::from_millis(1), &quiet()).await.unwrap();
        let (r, trunc) = l.run("echo hello; exit 3", "/cartridge", &BTreeMap::new(), 30, 1000).await.unwrap();
        assert_eq!((r.code, r.timed_out, r.stdout.as_str(), trunc), (Some(3), false, "hello", false));
        l.terminate().await.unwrap();
        assert!(l.terminated());
    }

    #[tokio::test]
    async fn the_sweep_terminates_only_our_pods_past_their_deadline() {
        let f = Fake::default();
        *f.pods.lock().unwrap() = vec![
            PodInfo { id: "a".into(), name: pod_name("x", 100), status: "RUNNING".into(), cost: None },
            PodInfo { id: "b".into(), name: pod_name("y", 10_000), status: "RUNNING".into(), cost: None },
            PodInfo { id: "c".into(), name: "someone-elses".into(), status: "RUNNING".into(), cost: None },
            PodInfo { id: "d".into(), name: pod_name("z", 50), status: "TERMINATED".into(), cost: None },
        ];
        assert_eq!(reap_stale(&f, 1000).await, vec!["a".to_string()]);
        assert_eq!(f.terminated.lock().unwrap().as_slice(), ["a"]);
    }

    /// LIVE smoke against the real provider (rents a pod: money). Ignored;
    /// run only on an explicit go. Generic: everything comes from env.
    ///   SB_GPU_SMOKE_SPEC  a GpuSpec TOML file (types, image, max_minutes, cap...)
    ///   SB_GPU_SMOKE_CART  host dir sent to /cartridge
    ///   SB_GPU_SMOKE_CMD   the command (cwd /cartridge)
    ///   SB_GPU_SMOKE_OUT   host dir /out is pulled into
    ///   RUNPOD_API_KEY (env or SKILLBRIDGE_KEYS_FILE), SKILLBRIDGE_RUNPOD_API optional
    /// The pod is terminated whatever happens (and terminates itself at max_minutes).
    #[tokio::test]
    #[ignore]
    async fn live_pod_smoke() {
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} not set"));
        let spec: GpuSpec = toml::from_str(&std::fs::read_to_string(env("SB_GPU_SMOKE_SPEC")).unwrap()).unwrap();
        let (cart, cmd, out) = (env("SB_GPU_SMOKE_CART"), env("SB_GPU_SMOKE_CMD"), env("SB_GPU_SMOKE_OUT"));
        let api: Arc<dyn PodApi> = Arc::new(RunPod::from_env().expect("no RunPod key"));
        let say = |m: String| eprintln!("smoke: {m}");
        let lease = launch(api, &spec, "smoke", Duration::from_secs(3), &say).await.unwrap();
        let limit = Duration::from_secs(spec.max_minutes as u64 * 60).saturating_sub(Duration::from_secs(60));
        let work = tokio::time::timeout(limit, async {
            lease.push_dir(Path::new(&cart), "/cartridge", true, "").await?;
            let mut env = spec.env.clone();
            env.insert("OUT_DIR".into(), "/out".into());
            if let Some(s) = &spec.setup {
                let (r, _) = lease.run(&format!("({s}) 2>&1"), "/cartridge", &env, 900, 8000).await?;
                eprintln!("smoke: setup rc={:?}\n{}", r.code, r.stdout);
            }
            let (r, _) = lease.run(&cmd, "/cartridge", &env, limit.as_secs(), 16000).await?;
            eprintln!("smoke: cmd rc={:?} timed_out={}\n{}", r.code, r.timed_out, r.stdout);
            lease.pull_out(Path::new(&out)).await?;
            Ok::<_, String>(r)
        })
        .await;
        let spent = lease.terminate().await;
        eprintln!("smoke: pod {} ({}, ${:.3}/h) terminate -> {:?}; elapsed estimate ${:.4}", lease.id, lease.gpu, lease.usd_hr, spent, lease.spent_usd());
        let r = work.expect("smoke hit its time limit").expect("smoke failed");
        assert_eq!(r.code, Some(0));
    }

    #[test]
    fn files_list_maps_stubs_back_to_their_files() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("skills/a")).unwrap();
        std::fs::write(d.path().join("skills/a/SKILL.md"), "x").unwrap();
        std::fs::write(d.path().join(format!("model.safetensors{STUB_SUFFIX}")), "{}").unwrap();
        assert_eq!(list_files(d.path()), vec!["model.safetensors".to_string(), "skills/a/SKILL.md".to_string()]);
    }
}
