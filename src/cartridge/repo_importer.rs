//! Universal repo → cartridge importer.
//!
//! `import_repo_cartridge` shallow-clones any Git URL (GitHub, Hugging Face,
//! GitLab, any Git host, or a local folder / `.cartridge` file) into
//! `workspaces/<repo-name>/`, turns its README.md into the playbook, detects
//! its entrypoints and preview image, and isolates `state/` from git.
//! `sync_repo_cartridge` pulls upstream with `--ff-only`, never touching state.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Serialize;
use tokio::process::Command;

use super::{detect, err, fnv, manifest_path, now_ms, readme, tar};
use super::{CartridgeInfo, CartridgeManifest, CartridgeMeta, Entrypoint, SourceType, CARTRIDGE_FILE, MANUAL_ID, PREVIEW_DIR};
use crate::workspace::{
    read_manifest, slugify, write_manifest, HelperDef, HelperRef, Manifest, Playbook, Settings, WorkspaceManager, WorkspaceMeta,
};
use crate::Result;

const CLONE_TIMEOUT: Duration = Duration::from_secs(600);
const EXCLUDE_MARK: &str = "# SkillBridge cartridge files (local only)";
const HELPER_PREFIX: &str = "repo-";

#[derive(Debug, Clone, Serialize)]
pub struct ImportResult {
    pub slug: String,
    pub manifest: CartridgeManifest,
    pub meta: CartridgeMeta,
    pub manual_parsed: bool,
    pub preview_found: bool,
    pub summary: String,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncResult {
    pub slug: String,
    pub before: String,
    pub after: String,
    pub updated: bool,
    pub manual_kept: bool,
    pub new_entrypoints: Vec<String>,
    pub message: String,
}

/// A parsed import source.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub kind: SourceType,
    /// What `git clone` gets (or the local path).
    pub clone_url: String,
    pub branch: Option<String>,
    /// Display form, e.g. `github.com/user/repo`.
    pub display: String,
    pub repo_name: String,
}

fn strip_suffix_git(s: &str) -> &str {
    s.strip_suffix(".git").unwrap_or(s)
}

/// Classify and normalize what the user pasted.
pub fn parse_source(input: &str) -> Result<Source> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(err("paste a repository URL or a local folder path"));
    }
    if raw.starts_with('-') || raw.chars().any(|c| c.is_control()) {
        return Err(err("that doesn't look like a repository URL"));
    }

    // Local folder or .cartridge file.
    let local = Path::new(raw);
    let looks_local = raw.starts_with('/') || raw.starts_with("./") || raw.starts_with(".\\")
        || (raw.len() > 2 && raw.as_bytes()[1] == b':' && raw.as_bytes()[0].is_ascii_alphabetic())
        || raw.starts_with("file://") || raw.starts_with("\\\\");
    if looks_local || local.exists() {
        let path = raw.strip_prefix("file://").unwrap_or(raw);
        let p = Path::new(path);
        if !p.exists() {
            return Err(err(format!("folder not found: {path}")));
        }
        let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "local".into());
        let kind = if path.ends_with(".cartridge") { SourceType::Shared } else { SourceType::Local };
        return Ok(Source { kind, clone_url: path.to_string(), branch: None, display: path.to_string(), repo_name: stem });
    }

    // scp-like git@host:owner/repo.git
    if let Some(rest) = raw.strip_prefix("git@") {
        let (host, path) = rest.split_once(':').ok_or_else(|| err("bad SSH URL"))?;
        let name = strip_suffix_git(path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)).to_string();
        return Ok(Source {
            kind: host_kind(host),
            clone_url: raw.to_string(),
            branch: None,
            display: format!("{host}/{}", strip_suffix_git(path)),
            repo_name: name,
        });
    }

    let with_scheme = if raw.contains("://") { raw.to_string() } else { format!("https://{raw}") };
    let (scheme, rest) = with_scheme.split_once("://").unwrap();
    if !matches!(scheme, "https" | "http" | "ssh" | "git") {
        return Err(err(format!("unsupported URL scheme `{scheme}`")));
    }
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let (host_port, path) = rest.split_once('/').ok_or_else(|| err("URL has no repository path"))?;
    let host = host_port.rsplit('@').next().unwrap_or(host_port).to_ascii_lowercase();
    let host_name = host.split(':').next().unwrap_or(&host).to_string();
    let kind = host_kind(&host_name);
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return Err(err("URL has no repository path"));
    }

    let (repo_segs, branch): (Vec<&str>, Option<String>) = match kind {
        SourceType::GitHub => {
            if segs.len() < 2 {
                return Err(err("GitHub URLs look like github.com/owner/repo"));
            }
            let branch = (segs.get(2) == Some(&"tree")).then(|| segs.get(3).map(|s| s.to_string())).flatten();
            (segs[..2].to_vec(), branch)
        }
        SourceType::HuggingFace => {
            // huggingface.co/spaces/u/r, /datasets/u/r, or /u/model
            let n = if matches!(segs[0], "spaces" | "datasets") { 3 } else { 2 };
            if segs.len() < n {
                return Err(err("Hugging Face URLs look like huggingface.co/spaces/owner/name"));
            }
            let branch = (segs.get(n) == Some(&"tree")).then(|| segs.get(n + 1).map(|s| s.to_string())).flatten();
            (segs[..n].to_vec(), branch)
        }
        _ => {
            // GitLab and friends: cut at `/-/` (tree, blob, ...).
            let cut = segs.iter().position(|s| *s == "-").unwrap_or(segs.len());
            let branch = (cut < segs.len() && segs.get(cut + 1) == Some(&"tree")).then(|| segs.get(cut + 2).map(|s| s.to_string())).flatten();
            (segs[..cut].to_vec(), branch)
        }
    };
    let repo_path = repo_segs.join("/");
    let repo_name = strip_suffix_git(repo_segs.last().copied().unwrap_or("repo")).to_string();
    let scheme = if scheme == "http" && kind != SourceType::Git { "https" } else { scheme };
    Ok(Source {
        kind,
        clone_url: format!("{scheme}://{host_port}/{repo_path}"),
        branch,
        display: format!("{host_name}/{}", strip_suffix_git(&repo_path)),
        repo_name,
    })
}

fn host_kind(host: &str) -> SourceType {
    let h = host.trim_start_matches("www.");
    if h == "github.com" {
        SourceType::GitHub
    } else if h == "huggingface.co" || h == "hf.co" {
        SourceType::HuggingFace
    } else if h == "gitlab.com" || h.contains("gitlab") {
        SourceType::GitLab
    } else {
        SourceType::Git
    }
}

/// Join a repo-relative path to `dir`, refusing anything that escapes it.
pub fn safe_join(dir: &Path, rel: &str) -> Option<PathBuf> {
    let rel = rel.trim_start_matches("./").trim_start_matches('/');
    let p = Path::new(rel);
    if rel.is_empty() || p.components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir)) {
        return None;
    }
    Some(dir.join(p))
}

async fn git(dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1") // never pull multi-GB model weights
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            err("Git isn't installed or not on PATH. Install Git (AUTO-LOAD can do it) and try again.")
        } else {
            err(format!("could not start git: {e}"))
        }
    })?;
    let out = tokio::time::timeout(CLONE_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| err("git timed out after 10 minutes"))??;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        let line = msg.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("git failed").trim();
        return Err(err(format!("git {}: {line}", args.first().unwrap_or(&""))));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Add SkillBridge's local-only paths to `.git/info/exclude` (idempotent).
pub fn exclude_local_files(dir: &Path, generated_config: bool) -> Result<()> {
    let git_dir = dir.join(".git");
    if !git_dir.is_dir() {
        return Ok(());
    }
    let info = git_dir.join("info");
    fs::create_dir_all(&info)?;
    let path = info.join("exclude");
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let mut wanted = vec![
        "/state/".to_string(),
        format!("/{PREVIEW_DIR}/"),
        "/workspace.toml".into(),
        format!("/playbooks/{MANUAL_ID}.md"),
        format!("/helpers/{HELPER_PREFIX}*.toml"),
    ];
    if generated_config {
        wanted.push(format!("/{CARTRIDGE_FILE}"));
    }
    let missing: Vec<_> = wanted.iter().filter(|w| !existing.lines().any(|l| l.trim() == w.as_str())).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut s = existing;
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    if !s.contains(EXCLUDE_MARK) {
        s.push_str(EXCLUDE_MARK);
        s.push('\n');
    }
    for w in missing {
        s.push_str(w);
        s.push('\n');
    }
    fs::write(path, s)?;
    Ok(())
}

fn read_readme(dir: &Path) -> Option<String> {
    let rd = fs::read_dir(dir).ok()?;
    let mut names: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    let pick = names
        .iter()
        .find(|n| n.eq_ignore_ascii_case("readme.md"))
        .or_else(|| names.iter().find(|n| n.to_ascii_lowercase().starts_with("readme")))?;
    fs::read_to_string(dir.join(pick)).ok()
}

/// Resolve the preview: README images first (non-badge), then asset folders.
/// Remote images are cached into `.cartridge_preview/`.
async fn find_preview(dir: &Path, info: &readme::ReadmeInfo, warnings: &mut Vec<String>) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(t) = &info.front.thumbnail {
        candidates.push(t.clone());
    }
    candidates.extend(info.images.iter().filter(|i| !readme::is_badge(i)).map(|i| i.url.clone()));
    for url in candidates.into_iter().take(6) {
        if url.starts_with("http://") || url.starts_with("https://") {
            let url = url.replace("/blob/", "/raw/");
            match download_image(&url, &dir.join(PREVIEW_DIR)).await {
                Ok(name) => return Some(format!("{PREVIEW_DIR}/{name}")),
                Err(e) => warnings.push(format!("preview {url}: {e}")),
            }
        } else if let Some(p) = safe_join(dir, url.split(['?', '#']).next().unwrap_or(&url)) {
            if p.is_file() && readme::mime_for(&url).is_some() {
                return Some(p.strip_prefix(dir).ok()?.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    // Asset folders.
    let named = |n: &str| {
        let l = n.to_ascii_lowercase();
        ["screenshot", "screen", "preview", "demo", "banner", "hero"].iter().any(|k| l.contains(k))
    };
    let folders: [(&str, bool); 9] = [
        ("screenshots", false), ("screenshot", false), (".github", true), ("assets", true), ("docs", true),
        ("docs/images", true), ("images", true), ("media", true), ("", true),
    ];
    for (folder, must_be_named) in folders {
        let d = if folder.is_empty() { dir.to_path_buf() } else { dir.join(folder) };
        let Ok(rd) = fs::read_dir(&d) else { continue };
        let mut files: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        files.sort();
        for f in files {
            if readme::mime_for(&f).is_some() && (!must_be_named || named(&f)) {
                let rel = if folder.is_empty() { f } else { format!("{folder}/{f}") };
                if dir.join(&rel).metadata().map(|m| m.len() as usize <= readme::MAX_IMAGE_BYTES).unwrap_or(false) {
                    return Some(rel);
                }
            }
        }
    }
    None
}

async fn download_image(url: &str, into: &Path) -> std::result::Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("SkillBridge-cartridge-importer")
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let mime = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let ext = readme::ext_for_mime(&mime).or_else(|| readme::mime_for(url).and_then(readme::ext_for_mime)).ok_or("not a raster image")?;
    if resp.content_length().is_some_and(|n| n as usize > readme::MAX_IMAGE_BYTES) {
        return Err("image too large".into());
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if bytes.len() > readme::MAX_IMAGE_BYTES {
        return Err("image too large".into());
    }
    fs::create_dir_all(into).map_err(|e| e.to_string())?;
    let name = format!("preview.{ext}");
    fs::write(into.join(&name), &bytes).map_err(|e| e.to_string())?;
    Ok(name)
}

/// The host's own social card for a repo (GitHub/Hugging Face), used as the
/// cover when the README has no picture.
pub fn social_card_url(source_url: &str) -> Option<String> {
    let u = source_url.trim().trim_end_matches('/').trim_end_matches(".git");
    let path = |host: &str| u.split_once(host).map(|(_, p)| p.trim_start_matches('/').split('/').take(3).map(str::to_string).collect::<Vec<_>>());
    if let Some(p) = path("github.com") {
        if p.len() >= 2 && !p[0].is_empty() && !p[1].is_empty() {
            return Some(format!("https://opengraph.githubassets.com/1/{}/{}", p[0], p[1]));
        }
    }
    if let Some(p) = path("huggingface.co") {
        return match p.as_slice() {
            [k, o, r] if k == "spaces" || k == "datasets" => Some(format!("https://cdn-thumbnails.huggingface.co/social-thumbnails/{k}/{o}/{r}.png")),
            [o, r, ..] if !o.is_empty() && !r.is_empty() => Some(format!("https://cdn-thumbnails.huggingface.co/social-thumbnails/models/{o}/{r}.png")),
            _ => None,
        };
    }
    None
}

/// Download the social card into `.cartridge_preview/cover.<ext>`.
pub async fn fetch_cover(dir: &Path, source_url: &str) -> Option<PathBuf> {
    let url = social_card_url(source_url)?;
    let tmp = dir.join(PREVIEW_DIR).join(".cover-tmp");
    let name = download_image(&url, &tmp).await.ok()?;
    let ext = name.rsplit('.').next().unwrap_or("png").to_string();
    let to = dir.join(PREVIEW_DIR).join(format!("cover.{ext}"));
    fs::rename(tmp.join(&name), &to).ok()?;
    let _ = fs::remove_dir_all(&tmp);
    Some(to)
}

fn title_case(slug: &str) -> String {
    slug.split(['-', '_', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            if ["cli", "api", "ui", "ai", "llm", "gpu", "mcp"].contains(&w.to_ascii_lowercase().as_str()) {
                return w.to_uppercase();
            }
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Everything derived from the files on disk (used by import and sync).
struct Analysis {
    manifest: CartridgeManifest,
    shipped_config: bool,
    manual: Playbook,
    manual_parsed: bool,
    readme_hash: String,
    summary: String,
    preview: Option<String>,
}

/// `trust_config`: false when cartridge.toml is one SkillBridge generated, so a
/// sync re-detects entrypoints from the updated files instead of reusing it.
async fn analyze(dir: &Path, src: &Source, warnings: &mut Vec<String>, trust_config: bool) -> Result<Analysis> {
    let config_text = if trust_config { fs::read_to_string(dir.join(CARTRIDGE_FILE)) } else { Err(std::io::ErrorKind::NotFound.into()) };
    let shipped: Option<CartridgeManifest> = match config_text {
        Ok(t) => match toml::from_str(&t) {
            Ok(m) => Some(m),
            Err(e) => {
                warnings.push(format!("cartridge.toml ignored: {e}"));
                None
            }
        },
        Err(_) => None,
    };
    let manual_src = shipped
        .as_ref()
        .and_then(|m| m.cartridge.manual.as_ref())
        .and_then(|p| safe_join(dir, p))
        .and_then(|p| fs::read_to_string(p).ok());
    let readme_text = manual_src.or_else(|| read_readme(dir));
    let manual_parsed = readme_text.is_some();
    if !manual_parsed {
        warnings.push("No README.md found; generated a minimal manual from the detected scripts".into());
    }
    let readme_text = readme_text.unwrap_or_default();
    let info = readme::parse(&readme_text);

    let name = shipped
        .as_ref()
        .map(|m| m.cartridge.name.clone())
        .filter(|n| !n.is_empty())
        .or_else(|| info.front.title.clone().map(|t| if t.contains(' ') { t } else { title_case(&t) }))
        .or_else(|| info.title.clone().filter(|t| t.len() <= 40 && !t.contains("http")))
        .unwrap_or_else(|| title_case(&src.repo_name));
    let summary = shipped
        .as_ref()
        .map(|m| m.cartridge.description.clone())
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| info.summary());

    let entrypoints: Vec<Entrypoint> = match &shipped {
        Some(m) if !m.entrypoints.is_empty() => m.entrypoints.clone(),
        _ => detect::entrypoints(dir, &info),
    };
    let preview = match shipped.as_ref().and_then(|m| m.cartridge.preview_image.clone()) {
        Some(p) if safe_join(dir, &p).is_some_and(|x| x.is_file()) => Some(p),
        _ => find_preview(dir, &info, warnings).await,
    };
    let version = shipped
        .as_ref()
        .map(|m| m.cartridge.version.clone())
        .filter(|v| !v.is_empty())
        .or_else(|| detect::version(dir))
        .unwrap_or_default();
    let extra = shipped.as_ref().map(|m| m.cartridge.triggers.clone()).unwrap_or_default();
    let trig = readme::triggers(&src.repo_name, &info, &extra);
    let body = readme::render_manual(&name, &src.display, &info, &entrypoints, &trig);
    let manual = Playbook {
        name: "README.md (Repo Manual)".into(),
        description: if summary.is_empty() { format!("How to operate {name}") } else { summary.clone() },
        triggers: trig,
        id: MANUAL_ID.into(),
        body,
    };
    let manifest = CartridgeManifest {
        cartridge: CartridgeInfo {
            name,
            version,
            description: summary.clone(),
            preview_image: preview.clone(),
            manual: shipped.as_ref().and_then(|m| m.cartridge.manual.clone()),
            triggers: extra,
            run_config: shipped.as_ref().and_then(|m| m.cartridge.run_config.clone()),
        },
        entrypoints,
        apps: shipped.as_ref().map(|m| m.apps.clone()).unwrap_or_default(),
    };
    Ok(Analysis {
        manifest,
        shipped_config: shipped.is_some(),
        manual,
        manual_parsed,
        readme_hash: fnv(&readme_text),
        summary,
        preview,
    })
}

fn helper_file(e: &Entrypoint) -> String {
    format!("{HELPER_PREFIX}{}.toml", slugify(&e.name).chars().take(48).collect::<String>())
}

fn helper_icon(kind: &str) -> &'static str {
    match kind {
        "python" | "node" | "ruby" => "code",
        "shell" | "powershell" => "terminal",
        "make" | "cargo" | "npm" => "wrench",
        _ => "terminal",
    }
}

/// Write workspace.toml, helpers/repo-*.toml and (optionally) the manual.
fn write_runtime_files(dir: &Path, slug: &str, a: &Analysis, meta: &CartridgeMeta, write_manual: bool) -> Result<()> {
    let helpers_dir = dir.join("helpers");
    fs::create_dir_all(&helpers_dir)?;
    // Drop stale generated helpers.
    if let Ok(rd) = fs::read_dir(&helpers_dir) {
        for e in rd.filter_map(|e| e.ok()) {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with(HELPER_PREFIX) && n.ends_with(".toml") {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    let mut refs = Vec::new();
    for e in &a.manifest.entrypoints {
        let file = helper_file(e);
        let mut params = toml::Table::new();
        params.insert("command".into(), toml::Value::String(e.command.clone()));
        params.insert("kind".into(), toml::Value::String(e.kind.clone()));
        params.insert("cwd".into(), toml::Value::String(".".into()));
        params.insert("output_dir".into(), toml::Value::String("state/outputs".into()));
        let def = HelperDef { name: e.name.clone(), description: e.description.clone(), app: None, tool: None, params };
        fs::write(helpers_dir.join(&file), toml::to_string_pretty(&def)?)?;
        refs.push(HelperRef { name: e.name.clone(), file, icon: helper_icon(&e.kind).into() });
    }
    if write_manual {
        fs::create_dir_all(dir.join("playbooks"))?;
        fs::write(dir.join("playbooks").join(format!("{MANUAL_ID}.md")), a.manual.render())?;
    }
    fs::create_dir_all(dir.join("state").join("outputs"))?;
    let old = read_manifest(&manifest_path(dir)).ok();
    let sandbox = old.as_ref().and_then(|o| o.sandbox.clone());
    let m = Manifest {
        workspace: WorkspaceMeta {
            name: a.manifest.cartridge.name.clone(),
            slug: slug.to_string(),
            description: a.summary.clone(),
            icon: "git".into(),
            boot_prompt: None,
        },
        helpers: refs,
        apps: a.manifest.apps.clone(),
        memory: old.as_ref().map(|o| o.memory.clone()).unwrap_or_default(),
        settings: old.map(|o| o.settings).unwrap_or_else(|| Settings { pinned_playbooks: vec![MANUAL_ID.into()], ..Default::default() }),
        cartridge: Some(meta.clone()),
        sandbox,
    };
    write_manifest(&manifest_path(dir), &m)?;
    if !a.shipped_config {
        fs::write(dir.join(CARTRIDGE_FILE), toml::to_string_pretty(&a.manifest)?)?;
    }
    Ok(())
}

/// Import a repository (or local folder / `.cartridge`) as a new cartridge.
pub async fn import_repo_cartridge(mgr: &WorkspaceManager, url: &str) -> Result<ImportResult> {
    let src = parse_source(url)?;
    let mut slug = slugify(&src.repo_name);
    if slug.is_empty() {
        slug = "repo".into();
    }
    let dir = mgr.root().join(&slug);
    if dir.exists() {
        return Err(err(format!("`{slug}` is already installed. Use Sync Updates on its card instead.")));
    }
    let mut warnings = Vec::new();

    let fetched: Result<()> = async {
        match src.kind {
            SourceType::Shared => tar::extract(Path::new(&src.clone_url), &dir),
            SourceType::Local if !Path::new(&src.clone_url).join(".git").exists() => {
                crate::workspace::copy_dir(Path::new(&src.clone_url), &dir, &["node_modules", "target", ".venv", "state"])
            }
            _ => {
                let url = if src.kind == SourceType::Local {
                    let abs = fs::canonicalize(&src.clone_url)?;
                    format!("file://{}", abs.to_string_lossy().replace('\\', "/"))
                } else {
                    src.clone_url.clone()
                };
                let target = dir.to_string_lossy().into_owned();
                let mut args = vec!["clone", "--depth", "1", "--single-branch"];
                if let Some(b) = &src.branch {
                    args.extend(["--branch", b.as_str()]);
                }
                args.extend(["--", url.as_str(), target.as_str()]);
                git(None, &args).await.map(|_| ())
            }
        }
    }
    .await;
    if let Err(e) = fetched {
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }

    let result: Result<ImportResult> = async {
        if matches!(src.kind, SourceType::Shared | SourceType::Local) && !dir.join(".git").exists() {
            if let Ok(m) = read_manifest(&manifest_path(&dir)) {
                return adopt_workspace(mgr, &dir, &slug, &src, m);
            }
        }
        let commit = if dir.join(".git").exists() { git(Some(&dir), &["rev-parse", "--short", "HEAD"]).await.unwrap_or_default() } else { String::new() };
        let a = analyze(&dir, &src, &mut warnings, true).await?;
        let now = now_ms();
        let source_url = match src.kind {
            SourceType::Local | SourceType::Shared => fs::canonicalize(&src.clone_url).map(|p| p.to_string_lossy().into_owned()).unwrap_or(src.display.clone()),
            _ => src.display.clone(),
        };
        let version = if a.manifest.cartridge.version.is_empty() && !commit.is_empty() { format!("git {commit}") } else { a.manifest.cartridge.version.clone() };
        let meta = CartridgeMeta {
            source_type: src.kind,
            source_url,
            branch: src.branch.clone(),
            commit,
            version,
            preview_image: a.preview.clone(),
            imported_at: now,
            synced_at: now,
            config_generated: !a.shipped_config,
            readme_hash: a.readme_hash.clone(),
            manual_hash: fnv(&a.manual.render()),
        };
        write_runtime_files(&dir, &slug, &a, &meta, true)?;
        exclude_local_files(&dir, !a.shipped_config)?;
        Ok(ImportResult {
            slug: slug.clone(),
            manifest: a.manifest,
            meta,
            manual_parsed: a.manual_parsed,
            preview_found: a.preview.is_some(),
            summary: a.summary,
            warnings: warnings.clone(),
        })
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    result
}

/// A `.cartridge` (or a copied SkillBridge workspace folder) already carries
/// its workspace.toml: keep it as-is and only record where it came from.
fn adopt_workspace(mgr: &WorkspaceManager, dir: &Path, slug: &str, src: &Source, mut m: Manifest) -> Result<ImportResult> {
    let now = now_ms();
    let mut meta = m.cartridge.clone().unwrap_or_default();
    meta.source_type = src.kind;
    meta.source_url = fs::canonicalize(&src.clone_url).map(|p| p.to_string_lossy().into_owned()).unwrap_or(src.display.clone());
    meta.imported_at = now;
    meta.synced_at = now;
    if meta.version.is_empty() {
        meta.version = "v1.0".into();
    }
    m.workspace.slug = slug.to_string();
    m.cartridge = Some(meta.clone());
    fs::create_dir_all(dir.join("state"))?;
    write_manifest(&manifest_path(dir), &m)?;
    let ws = mgr.load(slug)?;
    let entrypoints = ws
        .helpers
        .iter()
        .map(|h| Entrypoint {
            name: h.name.clone(),
            command: h.params.get("command").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            description: h.description.clone(),
            kind: h.params.get("kind").and_then(|v| v.as_str()).unwrap_or("helper").to_string(),
        })
        .collect();
    Ok(ImportResult {
        slug: slug.to_string(),
        manifest: CartridgeManifest {
            cartridge: CartridgeInfo {
                name: m.workspace.name.clone(),
                version: meta.version.clone(),
                description: m.workspace.description.clone(),
                preview_image: meta.preview_image.clone(),
                manual: None,
                triggers: vec![],
                run_config: None,
            },
            entrypoints,
            apps: m.apps.clone(),
        },
        preview_found: meta.preview_image.is_some(),
        meta,
        manual_parsed: !ws.playbooks.is_empty(),
        summary: m.workspace.description,
        warnings: vec![],
    })
}

/// Pull upstream changes (`git pull --ff-only`) and refresh the generated
/// files. `state/` and a manual the user edited are left alone.
pub async fn sync_repo_cartridge(mgr: &WorkspaceManager, slug: &str) -> Result<SyncResult> {
    let ws = mgr.load(slug)?;
    let dir = ws.dir.clone();
    let mut meta = ws.manifest.cartridge.clone().ok_or_else(|| err("this is a local workspace, not a repo cartridge"))?;
    let before = meta.commit.clone();
    let mut message;
    if dir.join(".git").is_dir() {
        git(Some(&dir), &["pull", "--ff-only"]).await?;
        meta.commit = git(Some(&dir), &["rev-parse", "--short", "HEAD"]).await.unwrap_or_default();
        message = if meta.commit == before { "Already up to date".to_string() } else { format!("Updated {before} → {}", meta.commit) };
    } else if meta.source_type == SourceType::Local && Path::new(&meta.source_url).is_dir() {
        crate::workspace::copy_dir(Path::new(&meta.source_url), &dir, &["node_modules", "target", ".venv", "state", ".git", "workspace.toml", "helpers", PREVIEW_DIR])?;
        message = "Re-copied from the source folder".into();
    } else {
        return Err(err("nothing to sync from: no git remote and no source folder"));
    }

    let src = Source {
        kind: meta.source_type,
        clone_url: meta.source_url.clone(),
        branch: meta.branch.clone(),
        display: meta.source_url.clone(),
        repo_name: slug.to_string(),
    };
    let mut warnings = Vec::new();
    let mut a = analyze(&dir, &src, &mut warnings, !meta.config_generated).await?;
    let old_names: Vec<String> = ws.helpers.iter().map(|h| h.name.clone()).collect();
    // Keep entrypoints the user added or edited in cartridge.toml / Studio.
    if let Ok(t) = fs::read_to_string(dir.join(CARTRIDGE_FILE)) {
        if let Ok(cur) = toml::from_str::<CartridgeManifest>(&t) {
            // Entries already in cartridge.toml (including Studio edits) win
            // over freshly detected ones with the same name.
            for e in cur.entrypoints {
                match a.manifest.entrypoints.iter_mut().find(|x| x.name == e.name) {
                    Some(x) => *x = e,
                    None => a.manifest.entrypoints.push(e),
                }
            }
        }
    }
    let new_entrypoints: Vec<String> =
        a.manifest.entrypoints.iter().map(|e| e.name.clone()).filter(|n| !old_names.contains(n)).collect();
    let manual_path = dir.join("playbooks").join(format!("{MANUAL_ID}.md"));
    let current_manual = fs::read_to_string(&manual_path).unwrap_or_default();
    let user_edited = !current_manual.is_empty() && fnv(&current_manual) != meta.manual_hash;
    let readme_changed = a.readme_hash != meta.readme_hash;
    let write_manual = !user_edited;
    if write_manual {
        meta.manual_hash = fnv(&a.manual.render());
    }
    meta.readme_hash = a.readme_hash.clone();
    meta.preview_image = a.preview.clone();
    if !a.manifest.cartridge.version.is_empty() {
        meta.version = a.manifest.cartridge.version.clone();
    }
    meta.synced_at = now_ms();
    if meta.config_generated {
        a.shipped_config = false; // regenerate our own cartridge.toml
    }
    write_runtime_files(&dir, slug, &a, &meta, write_manual)?;
    exclude_local_files(&dir, meta.config_generated)?;
    if user_edited && readme_changed {
        message.push_str("; README changed upstream but your edited manual was kept");
    }
    Ok(SyncResult {
        slug: slug.to_string(),
        updated: meta.commit != before,
        before,
        after: meta.commit,
        manual_kept: user_edited,
        new_entrypoints,
        message,
    })
}

/// Save an edited `cartridge.toml` and regenerate the runtime files from it.
pub async fn save_cartridge_config(mgr: &WorkspaceManager, slug: &str, text: &str) -> Result<crate::workspace::Workspace> {
    let parsed: CartridgeManifest = toml::from_str(text).map_err(|e| err(format!("cartridge.toml: {e}")))?;
    let ws = mgr.load(slug)?;
    let dir = ws.dir.clone();
    match ws.manifest.cartridge.clone() {
        Some(meta) => {
            fs::write(dir.join(CARTRIDGE_FILE), text)?;
            let src = Source { kind: meta.source_type, clone_url: meta.source_url.clone(), branch: None, display: meta.source_url.clone(), repo_name: slug.into() };
            let mut w = Vec::new();
            let mut a = analyze(&dir, &src, &mut w, false).await?;
            a.shipped_config = true; // never overwrite what the user just wrote
            a.manifest = parsed;
            let manual_path = dir.join("playbooks").join(format!("{MANUAL_ID}.md"));
            let edited = fs::read_to_string(&manual_path).map(|m| fnv(&m) != meta.manual_hash).unwrap_or(false);
            let mut meta = meta;
            meta.config_generated = false; // the user owns cartridge.toml now
            meta.preview_image = a.manifest.cartridge.preview_image.clone().or(meta.preview_image);
            if !a.manifest.cartridge.version.is_empty() {
                meta.version = a.manifest.cartridge.version.clone();
            }
            if !edited {
                meta.manual_hash = fnv(&a.manual.render());
            }
            write_runtime_files(&dir, slug, &a, &meta, !edited)?;
        }
        None => {
            // Local workspace: config edits name/description/apps only.
            let mut m = ws.manifest.clone();
            m.workspace.name = parsed.cartridge.name;
            m.workspace.description = parsed.cartridge.description;
            m.apps = parsed.apps;
            write_manifest(&manifest_path(&dir), &m)?;
        }
    }
    mgr.load(slug)
}

#[cfg(test)]
mod tests {
    #[test]
    fn social_cards() {
        assert_eq!(super::social_card_url("https://github.com/yt-dlp/yt-dlp.git").unwrap(), "https://opengraph.githubassets.com/1/yt-dlp/yt-dlp");
        assert!(super::social_card_url("https://huggingface.co/spaces/a/b").unwrap().ends_with("spaces/a/b.png"));
        assert!(super::social_card_url("https://example.com/x").is_none());
    }

    use super::*;

    #[test]
    fn classifies_sources() {
        let g = parse_source("github.com/username/video-clipper-cli").unwrap();
        assert_eq!(g.kind, SourceType::GitHub);
        assert_eq!(g.clone_url, "https://github.com/username/video-clipper-cli");
        assert_eq!(g.repo_name, "video-clipper-cli");

        let t = parse_source("https://github.com/o/r/tree/dev/src").unwrap();
        assert_eq!((t.clone_url.as_str(), t.branch.as_deref()), ("https://github.com/o/r", Some("dev")));

        let h = parse_source("https://huggingface.co/spaces/abidlabs/whisper/tree/main").unwrap();
        assert_eq!(h.kind, SourceType::HuggingFace);
        assert_eq!(h.clone_url, "https://huggingface.co/spaces/abidlabs/whisper");
        assert_eq!(h.repo_name, "whisper");

        let l = parse_source("https://gitlab.com/group/sub/tool.git/-/tree/main").unwrap();
        assert_eq!(l.kind, SourceType::GitLab);
        assert_eq!(l.clone_url, "https://gitlab.com/group/sub/tool.git");
        assert_eq!(l.repo_name, "tool");

        assert_eq!(parse_source("git@codeberg.org:me/thing.git").unwrap().kind, SourceType::Git);
        assert!(parse_source("--upload-pack=evil").is_err());
        assert!(parse_source("ftp://x.org/a/b").is_err());
    }

    #[test]
    fn safe_join_blocks_escape() {
        let d = Path::new("/w/r");
        assert!(safe_join(d, "../../etc/passwd").is_none());
        assert_eq!(safe_join(d, "./docs/a.png").unwrap(), Path::new("/w/r/docs/a.png"));
    }
}
