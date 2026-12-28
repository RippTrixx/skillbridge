//! Server-side agent event feed: what any agent is doing right now, so the
//! widow can follow work the open page didn't start (an API client, the
//! Miner, a Skill Gateway call, P2).
//!
//! One global broadcast channel. Emitting is a cheap `send` that is skipped
//! when nobody listens, never blocks and never fails the caller. Who is
//! acting comes from a task-local [`Ctx`] set where the work enters the
//! server (`/api/invoke`, the Miner's task, a gateway call).

use std::future::Future;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// Who is doing the work.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Actor {
    /// The console's own page (sent `X-DOS-Client: ui`).
    User,
    /// P2, the co-op agent.
    P2,
    /// The Skill Miner (mine, prove, re-test, coverage scan).
    Miner,
    /// A Skill Gateway (MCP) tools/call.
    Gateway,
    /// Anything else calling /api/invoke (scripts, other agents).
    Api,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    StepStart,
    StepEnd,
    FileWritten,
    SkillRead,
    Verify,
    ProveStart,
    ProveEnd,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentEvent {
    pub ts: i64,
    pub actor: Actor,
    /// Who started the job the actor is running (e.g. the Miner started by
    /// an API call), when that is someone else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<Actor>,
    #[serde(rename = "type")]
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub box_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cartridge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Longest command text carried in an event.
pub const CMD_CHARS: usize = 240;

impl AgentEvent {
    /// A new event stamped now, with the current task's actor.
    pub fn new(kind: Kind) -> Self {
        let c = current();
        AgentEvent { ts: crate::kernel::now_ms(), actor: c.actor, via: c.via, kind, box_id: None, cartridge: None, cmd: None, exit: None, ok: None, skill: None, path: None }
    }
    pub fn actor(mut self, a: Actor) -> Self {
        self.actor = a;
        if self.via == Some(a) {
            self.via = None;
        }
        self
    }
    pub fn in_box(mut self, id: &str, cartridge: &str) -> Self {
        self.box_id = Some(id.to_string()).filter(|s| !s.is_empty());
        self.cartridge = Some(cartridge.to_string()).filter(|s| !s.is_empty());
        self
    }
    pub fn cartridge(mut self, slug: &str) -> Self {
        self.cartridge = Some(slug.to_string()).filter(|s| !s.is_empty());
        self
    }
    pub fn cmd(mut self, c: &str) -> Self {
        self.cmd = Some(clip(c.trim(), CMD_CHARS));
        self
    }
    pub fn exit(mut self, e: Option<i32>) -> Self {
        self.exit = e;
        self
    }
    pub fn ok(mut self, ok: bool) -> Self {
        self.ok = Some(ok);
        self
    }
    pub fn skill(mut self, s: &str) -> Self {
        self.skill = Some(s.to_string()).filter(|s| !s.is_empty());
        self
    }
    pub fn path(mut self, p: &str) -> Self {
        self.path = Some(p.to_string());
        self
    }
    /// Send it (dropped when nobody listens).
    pub fn emit(self) {
        emit(self);
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
    out.push('…');
    out
}

// ------------------------------------------------------------------ bus

fn bus() -> &'static broadcast::Sender<AgentEvent> {
    static BUS: OnceLock<broadcast::Sender<AgentEvent>> = OnceLock::new();
    BUS.get_or_init(|| broadcast::channel(512).0)
}

/// Is anyone listening? Callers skip extra work (like scanning /out) when not.
pub fn active() -> bool {
    bus().receiver_count() > 0
}

pub fn subscribe() -> broadcast::Receiver<AgentEvent> {
    bus().subscribe()
}

/// Never blocks; a slow listener just lags and skips (broadcast semantics).
pub fn emit(ev: AgentEvent) {
    let b = bus();
    if b.receiver_count() > 0 {
        let _ = b.send(ev);
    }
}

// ------------------------------------------------------------------ actor context

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ctx {
    pub actor: Actor,
    pub via: Option<Actor>,
}

tokio::task_local! {
    static CTX: Ctx;
}

/// The actor of the running task; `api` outside any scope.
pub fn current() -> Ctx {
    CTX.try_with(|c| *c).unwrap_or(Ctx { actor: Actor::Api, via: None })
}

/// Run `f` as `actor`. Inside another actor's scope, that actor becomes `via`
/// (the Miner started by an API call is actor miner, via api).
pub async fn scope<F: Future>(actor: Actor, f: F) -> F::Output {
    let outer = CTX.try_with(|c| *c).ok();
    let via = match outer {
        Some(o) if o.actor != actor => Some(o.via.unwrap_or(o.actor)),
        Some(o) => o.via,
        None => None,
    };
    CTX.scope(Ctx { actor, via }, f).await
}

/// The context for work the current task hands to a spawned task run by
/// `actor` (task-locals don't cross `tokio::spawn`).
pub fn child(actor: Actor) -> Ctx {
    let o = current();
    let via = if o.actor == actor { o.via } else { Some(o.via.unwrap_or(o.actor)) };
    Ctx { actor, via }
}

/// Run `f` with an explicit context (a task spawned by a job keeps the
/// context it was started in).
pub async fn scope_ctx<F: Future>(c: Ctx, f: F) -> F::Output {
    CTX.scope(c, f).await
}

/// The actor for an /api/invoke call from its headers: the console's page
/// sends `X-DOS-Client: ui` (and `X-DOS-Actor: p2` for P2's commands);
/// anything else is `api`.
pub fn actor_from_headers(client: Option<&str>, actor: Option<&str>) -> Actor {
    if client.map(str::trim) != Some("ui") {
        return Actor::Api;
    }
    match actor.map(str::trim) {
        Some("p2") => Actor::P2,
        _ => Actor::User,
    }
}

// ------------------------------------------------------------------ command kinds

/// What a shell command is, for the events it raises. Mirrors
/// `stepKind()` in src/widow/director.ts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CmdKind {
    /// Runs a skill's verify.sh (skill name when the path shows it).
    Verify(Option<String>),
    /// Reads a SKILL.md (skill name when the path shows it).
    SkillRead(Option<String>),
    Step,
}

fn tokens(cmd: &str) -> impl Iterator<Item = &str> {
    cmd.split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '"' | '\'' | '`'))
        .filter(|t| !t.is_empty())
}

/// `<...>/skills/<name>/<rest>` or `<name>/<rest>` -> name.
fn skill_from_path(tok: &str, rest: &str) -> Option<String> {
    let t = tok.trim_end_matches(rest).trim_end_matches('/');
    let name = t.rsplit('/').next()?;
    let ok = !name.is_empty() && name != "." && name != ".." && !name.starts_with('$') && name != "scripts" && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    ok.then(|| name.to_string())
}

pub fn cmd_kind(cmd: &str) -> CmdKind {
    if let Some(t) = tokens(cmd).find(|t| *t == "verify.sh" || t.ends_with("/verify.sh")) {
        let name = if t.ends_with("scripts/verify.sh") { skill_from_path(t, "scripts/verify.sh") } else { None };
        return CmdKind::Verify(name);
    }
    let toks: Vec<&str> = tokens(cmd).collect();
    let reader = |t: &str| matches!(t.rsplit('/').next().unwrap_or(t), "cat" | "less" | "head" | "sed" | "bat");
    for (i, t) in toks.iter().enumerate() {
        if (*t == "SKILL.md" || t.ends_with("/SKILL.md")) && toks[..i].iter().any(|p| reader(p)) {
            return CmdKind::SkillRead(skill_from_path(t, "SKILL.md"));
        }
    }
    CmdKind::Step
}

/// Start and end events for one exec in box `id` of cartridge `slug`.
pub fn exec_started(id: &str, slug: &str, cmd: &str) {
    if !active() {
        return;
    }
    let base = |k| AgentEvent::new(k).in_box(id, slug).cmd(cmd);
    match cmd_kind(cmd) {
        CmdKind::SkillRead(name) => base(Kind::SkillRead).skill(name.as_deref().unwrap_or("")).emit(),
        CmdKind::Verify(name) => base(Kind::StepStart).skill(name.as_deref().unwrap_or("")).emit(),
        CmdKind::Step => base(Kind::StepStart).emit(),
    }
}

pub fn exec_ended(id: &str, slug: &str, cmd: &str, exit: Option<i32>, timed_out: bool) {
    if !active() {
        return;
    }
    let ok = exit == Some(0) && !timed_out;
    let base = |k| AgentEvent::new(k).in_box(id, slug).cmd(cmd).exit(exit).ok(ok);
    match cmd_kind(cmd) {
        CmdKind::Verify(name) => base(Kind::Verify).skill(name.as_deref().unwrap_or("")).emit(),
        _ => base(Kind::StepEnd).emit(),
    }
}

/// Most file_written events sent for one exec (the newest win).
pub const MAX_FILE_EVENTS: usize = 6;
/// Files looked at per /out scan.
pub const MAX_SCAN: usize = 4000;

/// Files under `out` modified at or after `since_ms` (relative paths, newest
/// last, at most `MAX_FILE_EVENTS`). Bounded walk; symlinks skipped.
pub fn fresh_files(out: &std::path::Path, since_ms: i64) -> Vec<String> {
    let mut found: Vec<(i64, String)> = vec![];
    let mut seen = 0usize;
    let mut stack = vec![out.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            seen += 1;
            if seen > MAX_SCAN {
                break;
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let p = e.path();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                let m = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64).unwrap_or(0);
                if m >= since_ms {
                    found.push((m, p.strip_prefix(out).unwrap_or(&p).display().to_string()));
                }
            }
        }
    }
    found.sort();
    let n = found.len();
    found.into_iter().skip(n.saturating_sub(MAX_FILE_EVENTS)).map(|(_, p)| p).collect()
}

/// After an exec: send file_written for what it wrote to /out. Runs in the
/// background so the exec answer never waits on the scan.
pub fn files_after(id: &str, slug: &str, out: std::path::PathBuf, since_ms: i64) {
    if !active() {
        return;
    }
    let proto = AgentEvent::new(Kind::FileWritten).in_box(id, slug);
    tokio::spawn(async move {
        let files = tokio::task::spawn_blocking(move || fresh_files(&out, since_ms)).await.unwrap_or_default();
        for f in files {
            let mut e = proto.clone();
            e.ts = crate::kernel::now_ms();
            if let Some((skill, _)) = skill_of_out_path(&f) {
                e = e.skill(&skill);
            }
            e.path(&f).emit();
        }
    });
}

// ------------------------------------------------------------------ skill files (live follow)

/// Is `name` a plain skill folder name (no separators, no dots-only)?
fn plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && name.len() <= 128 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `skills/<name>/<rest>` (a path relative to a box's /out) -> (name, rest).
/// None for anything else (REPORT.md, ORE.json, odd paths).
pub fn skill_of_out_path(rel: &str) -> Option<(String, String)> {
    let rest = rel.strip_prefix("skills/")?;
    let (name, file) = rest.split_once('/')?;
    (plain_name(name) && !file.is_empty() && !file.ends_with('/')).then(|| (name.to_string(), file.to_string()))
}

/// One skill file SkillBridge itself wrote on the host into box `id`'s
/// /out/skills/<skill>/<rel> (the compiler, a dry one-shot reply). The
/// event path is relative to /out, like the /out scan's.
pub fn skill_file_written(id: &str, slug: &str, skill: &str, rel: &str) {
    if !active() || !plain_name(skill) {
        return;
    }
    AgentEvent::new(Kind::FileWritten).in_box(id, slug).skill(skill).path(&format!("skills/{skill}/{rel}")).emit();
}

/// Files of one skill folder, relative to it: SKILL.md first, then the
/// rest sorted. Bounded; symlinks skipped.
pub fn skill_files(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    let mut stack = vec![dir.to_path_buf()];
    let mut seen = 0usize;
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            seen += 1;
            if seen > MAX_SCAN {
                break;
            }
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                if let Ok(r) = p.strip_prefix(dir) {
                    v.push(r.display().to_string());
                }
            }
        }
    }
    v.sort_by_key(|f| (f != "SKILL.md", f.clone()));
    v
}

/// file_written for every file of the skill folders `names` under
/// `out_skills` (box `id`'s /out/skills): a dry one-shot reply's skills.
pub fn skill_dirs_written(id: &str, slug: &str, out_skills: &std::path::Path, names: &[String]) {
    if !active() {
        return;
    }
    for n in names {
        for f in skill_files(&out_skills.join(n)) {
            skill_file_written(id, slug, n, &f);
        }
    }
}

/// Most bytes the live-file read returns (the tail is cut).
pub const LIVE_MAX_BYTES: usize = 512 * 1024;

/// A file being written under a box's /out/skills, read for the Workbench.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct LiveFile {
    pub path: String,
    pub skill: String,
    pub size: u64,
    pub mtime_ms: i64,
    pub text: String,
    pub truncated: bool,
    pub binary: bool,
}

/// Resolve `rel` under `out` for the live read: only
/// `skills/<name>/<file>`, no absolute paths, `..`, backslashes or NULs,
/// and the real (symlink-resolved) file must sit under `out/skills`.
pub fn live_path(out: &std::path::Path, rel: &str) -> std::result::Result<std::path::PathBuf, String> {
    let bad = rel.is_empty() || rel.len() > 1024 || rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') || rel.split('/').any(|c| c.is_empty() || c == "." || c == "..");
    if bad || skill_of_out_path(rel).is_none() {
        return Err("only files under skills/<name>/ can be read".into());
    }
    let base = out.join("skills").canonicalize().map_err(|_| "no skills in this box's /out".to_string())?;
    let file = out.join(rel).canonicalize().map_err(|_| "no such file".to_string())?;
    if !file.starts_with(&base) || file == base || !file.is_file() {
        return Err("no such file".into());
    }
    Ok(file)
}

/// Read a live file (see [`live_path`]); text, at most [`LIVE_MAX_BYTES`].
pub fn read_live(out: &std::path::Path, rel: &str) -> std::result::Result<LiveFile, String> {
    use std::io::Read;
    let file = live_path(out, rel)?;
    let meta = std::fs::metadata(&file).map_err(|e| e.to_string())?;
    let mtime_ms = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64).unwrap_or(0);
    let mut buf = vec![];
    std::fs::File::open(&file).and_then(|f| f.take(LIVE_MAX_BYTES as u64).read_to_end(&mut buf)).map_err(|e| e.to_string())?;
    let binary = buf.iter().take(8192).any(|b| *b == 0);
    let text = if binary { String::new() } else { String::from_utf8_lossy(&buf).into_owned() };
    let skill = skill_of_out_path(rel).map(|x| x.0).unwrap_or_default();
    Ok(LiveFile { path: rel.to_string(), skill, size: meta.len(), mtime_ms, text, truncated: meta.len() > LIVE_MAX_BYTES as u64, binary })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_to_the_wire_shape() {
        let e = AgentEvent { ts: 5, actor: Actor::Api, via: None, kind: Kind::ProveEnd, box_id: Some("b1".into()), cartridge: Some("rea".into()), cmd: None, exit: None, ok: Some(true), skill: Some("x".into()), path: None };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v, serde_json::json!({ "ts": 5, "actor": "api", "type": "prove_end", "box_id": "b1", "cartridge": "rea", "ok": true, "skill": "x" }));
        let back: AgentEvent = serde_json::from_value(v).unwrap();
        assert_eq!(back, e);
        for (k, s) in [(Kind::StepStart, "step_start"), (Kind::StepEnd, "step_end"), (Kind::FileWritten, "file_written"), (Kind::SkillRead, "skill_read"), (Kind::Verify, "verify"), (Kind::ProveStart, "prove_start")] {
            assert_eq!(serde_json::to_value(k).unwrap(), serde_json::json!(s));
        }
        for (a, s) in [(Actor::User, "user"), (Actor::P2, "p2"), (Actor::Miner, "miner"), (Actor::Gateway, "gateway")] {
            assert_eq!(serde_json::to_value(a).unwrap(), serde_json::json!(s));
        }
        let long = "x".repeat(1000);
        assert_eq!(AgentEvent::new(Kind::StepStart).cmd(&long).cmd.unwrap().chars().count(), CMD_CHARS);
    }

    #[test]
    fn command_kinds() {
        assert_eq!(cmd_kind("cd /cartridge; timeout 100 bash \"${OUT_DIR:-/out}/skills/rea-elf/scripts/verify.sh\" 2>&1"), CmdKind::Verify(Some("rea-elf".into())));
        assert_eq!(cmd_kind("bash verify.sh"), CmdKind::Verify(None));
        assert_eq!(cmd_kind("cat /cartridge/.dos/skills/rea-x-dry/SKILL.md"), CmdKind::SkillRead(Some("rea-x-dry".into())));
        assert_eq!(cmd_kind("head -50 SKILL.md"), CmdKind::SkillRead(None));
        assert_eq!(cmd_kind("ls skills/a/SKILL.md"), CmdKind::Step);
        assert_eq!(cmd_kind("npm test"), CmdKind::Step);
        assert_eq!(cmd_kind("echo verify.shx"), CmdKind::Step);
    }

    #[test]
    fn actor_headers() {
        assert_eq!(actor_from_headers(Some("ui"), None), Actor::User);
        assert_eq!(actor_from_headers(Some("ui"), Some("p2")), Actor::P2);
        assert_eq!(actor_from_headers(None, Some("p2")), Actor::Api);
        assert_eq!(actor_from_headers(Some("curl"), None), Actor::Api);
    }

    #[tokio::test]
    async fn scopes_mark_actor_and_via() {
        assert_eq!(current().actor, Actor::Api);
        let c = scope(Actor::Api, async { scope(Actor::Miner, async { current() }).await }).await;
        assert_eq!(c, Ctx { actor: Actor::Miner, via: Some(Actor::Api) });
        let c = scope(Actor::User, async { scope(Actor::Miner, async { scope(Actor::P2, async { current() }).await }).await }).await;
        assert_eq!(c, Ctx { actor: Actor::P2, via: Some(Actor::User) });
        let e = scope(Actor::Gateway, async { AgentEvent::new(Kind::StepStart) }).await;
        assert_eq!((e.actor, e.via), (Actor::Gateway, None));
        let c = scope(Actor::User, async { child(Actor::Miner) }).await;
        assert_eq!(c, Ctx { actor: Actor::Miner, via: Some(Actor::User) });
        let inner = tokio::spawn(scope_ctx(c, async { AgentEvent::new(Kind::ProveStart) })).await.unwrap();
        assert_eq!((inner.actor, inner.via), (Actor::Miner, Some(Actor::User)));
        let e = AgentEvent::new(Kind::StepStart).actor(Actor::Gateway);
        assert_eq!((e.actor, e.via), (Actor::Gateway, None));
    }

    #[tokio::test]
    async fn emits_only_with_listeners_and_in_order() {
        // Nobody listening: nothing to do, no error.
        exec_started("nobody", "c", "true");
        let mut rx = subscribe();
        let id = "box-emit-test";
        scope(Actor::Api, async {
            exec_started(id, "rea", "cat skills/foo/SKILL.md");
            exec_ended(id, "rea", "cat skills/foo/SKILL.md", Some(0), false);
            exec_started(id, "rea", "bash out/skills/foo/scripts/verify.sh");
            exec_ended(id, "rea", "bash out/skills/foo/scripts/verify.sh", Some(1), false);
        })
        .await;
        let mut mine = vec![];
        while mine.len() < 4 {
            let e = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await.expect("event").expect("open");
            if e.box_id.as_deref() == Some(id) {
                mine.push(e);
            }
        }
        let kinds: Vec<Kind> = mine.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![Kind::SkillRead, Kind::StepEnd, Kind::StepStart, Kind::Verify]);
        assert!(mine.iter().all(|e| e.actor == Actor::Api && e.cartridge.as_deref() == Some("rea")));
        assert_eq!(mine[0].skill.as_deref(), Some("foo"));
        assert_eq!((mine[3].ok, mine[3].exit, mine[3].skill.as_deref()), (Some(false), Some(1), Some("foo")));
    }

    #[tokio::test]
    async fn files_written_after_exec() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("old")).unwrap();
        std::fs::write(d.path().join("old/a.txt"), "x").unwrap();
        let since = crate::kernel::now_ms() + 50_000; // nothing is that new
        assert!(fresh_files(d.path(), since).is_empty());
        let all = fresh_files(d.path(), 0);
        assert_eq!(all, vec!["old/a.txt".to_string()]);
        for i in 0..10 {
            std::fs::write(d.path().join(format!("f{i}.txt")), "y").unwrap();
        }
        assert_eq!(fresh_files(d.path(), 0).len(), MAX_FILE_EVENTS);

        let mut rx = subscribe();
        let id = "box-files-test";
        scope(Actor::Gateway, async { files_after(id, "rea", d.path().to_path_buf(), 0) }).await;
        let mut got = vec![];
        while got.len() < MAX_FILE_EVENTS {
            let e = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await.expect("event").expect("open");
            if e.box_id.as_deref() == Some(id) {
                assert_eq!((e.kind, e.actor), (Kind::FileWritten, Actor::Gateway));
                got.push(e.path.unwrap());
            }
        }
        assert_eq!(got.len(), MAX_FILE_EVENTS);
    }

    #[test]
    fn skill_paths_from_out() {
        assert_eq!(skill_of_out_path("skills/rea-elf/SKILL.md"), Some(("rea-elf".into(), "SKILL.md".into())));
        assert_eq!(skill_of_out_path("skills/rea-elf/scripts/run.sh"), Some(("rea-elf".into(), "scripts/run.sh".into())));
        assert_eq!(skill_of_out_path("skills/REPORT.md"), None);
        assert_eq!(skill_of_out_path("skills/../x/SKILL.md"), None);
        assert_eq!(skill_of_out_path("wet-ref/a.md"), None);
        assert_eq!(skill_of_out_path("skills/a/"), None);
    }

    #[test]
    fn live_reads_are_sandboxed() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("out");
        std::fs::create_dir_all(out.join("skills/a/scripts")).unwrap();
        std::fs::write(out.join("skills/a/SKILL.md"), "---\nname: a\n---\n").unwrap();
        std::fs::write(out.join("skills/a/scripts/run.sh"), "#!/usr/bin/env bash\n").unwrap();
        std::fs::write(out.join("skills/REPORT.md"), "Verdict: MINE").unwrap();
        std::fs::write(out.join("ORE.json"), "[]").unwrap();
        std::fs::write(d.path().join("secret.txt"), "nope").unwrap();
        let f = read_live(&out, "skills/a/SKILL.md").unwrap();
        assert_eq!((f.skill.as_str(), f.text.as_str(), f.truncated, f.binary), ("a", "---\nname: a\n---\n", false, false));
        assert!(read_live(&out, "skills/a/scripts/run.sh").is_ok());
        for bad in ["skills/REPORT.md", "ORE.json", "/etc/passwd", "skills/a/../../ORE.json", "skills/a/../../../secret.txt", "skills/../../secret.txt", "skills/a//SKILL.md", "skills/./a/SKILL.md", "skills\\a\\SKILL.md", "skills/a/nope.md", "skills/a/scripts", "", "skills/a/SKILL.md\0"] {
            assert!(read_live(&out, bad).is_err(), "{bad} must be refused");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(d.path().join("secret.txt"), out.join("skills/a/link.txt")).unwrap();
            assert!(read_live(&out, "skills/a/link.txt").is_err(), "a symlink out of skills/ must be refused");
            std::os::unix::fs::symlink(d.path(), out.join("skills/esc")).unwrap();
            assert!(read_live(&out, "skills/esc/secret.txt").is_err());
        }
        std::fs::write(out.join("skills/a/assets.bin"), [0u8, 1, 2]).unwrap();
        assert!(read_live(&out, "skills/a/assets.bin").unwrap().binary);
        std::fs::write(out.join("skills/a/big.txt"), "x".repeat(LIVE_MAX_BYTES + 10)).unwrap();
        let big = read_live(&out, "skills/a/big.txt").unwrap();
        assert!(big.truncated && big.text.len() == LIVE_MAX_BYTES);
    }

    #[tokio::test]
    async fn host_skill_writes_emit_file_written() {
        let d = tempfile::tempdir().unwrap();
        let skills = d.path().join("skills");
        std::fs::create_dir_all(skills.join("dry-one/scripts")).unwrap();
        std::fs::write(skills.join("dry-one/scripts/verify.sh"), "x").unwrap();
        std::fs::write(skills.join("dry-one/SKILL.md"), "x").unwrap();
        std::fs::write(skills.join("dry-one/scripts/run.sh"), "x").unwrap();
        assert_eq!(skill_files(&skills.join("dry-one")), vec!["SKILL.md", "scripts/run.sh", "scripts/verify.sh"]);
        let mut rx = subscribe();
        let id = "box-host-write-test";
        scope(Actor::Miner, async {
            skill_file_written(id, "rea", "rea-scan", "SKILL.md");
            skill_file_written(id, "rea", "../evil", "SKILL.md");
            skill_dirs_written(id, "rea", &skills, &["dry-one".to_string()]);
        })
        .await;
        let mut got = vec![];
        while got.len() < 4 {
            let e = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await.expect("event").expect("open");
            if e.box_id.as_deref() == Some(id) {
                assert_eq!((e.kind, e.actor, e.cartridge.as_deref()), (Kind::FileWritten, Actor::Miner, Some("rea")));
                got.push((e.skill.unwrap(), e.path.unwrap()));
            }
        }
        assert_eq!(got[0], ("rea-scan".to_string(), "skills/rea-scan/SKILL.md".to_string()));
        assert_eq!(got[1], ("dry-one".to_string(), "skills/dry-one/SKILL.md".to_string()));
        assert_eq!(got[3].1, "skills/dry-one/scripts/verify.sh");
        assert!(got.iter().all(|(s, _)| s != "../evil"));
    }

    #[tokio::test]
    async fn box_scan_events_carry_the_skill() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("skills/wet-a/scripts")).unwrap();
        std::fs::write(d.path().join("skills/wet-a/scripts/run.sh"), "x").unwrap();
        let mut rx = subscribe();
        let id = "box-scan-skill-test";
        scope(Actor::Miner, async { files_after(id, "rea", d.path().to_path_buf(), 0) }).await;
        loop {
            let e = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await.expect("event").expect("open");
            if e.box_id.as_deref() == Some(id) {
                assert_eq!((e.skill.as_deref(), e.path.as_deref()), (Some("wet-a"), Some("skills/wet-a/scripts/run.sh")));
                break;
            }
        }
    }
}
