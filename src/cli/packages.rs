//! Installing a SkillBridge package from a local folder or a git URL
//! (`skillbridge install <path|url>`). Nothing is bundled in the binary:
//! `skillbridge init` creates an empty library.
//!
//! A package is the folder `skillbridge package <slug>` writes (`PURPOSE.md`,
//! `USAGE.md`, `manifest.json` with a sha256 of every file, `skills/<name>/`
//! with the proven skills) plus, optionally:
//! * `unproven/<name>/`: skills shipped unproven (`skillbridge prove`
//!   verifies them on the user's machine), with `unproven/SHA256SUMS`;
//! * `recipe/`: the box recipe for the program (`sandbox.toml`, the
//!   `[sandbox]` table; `run-config.toml`; `files/`, copied into the
//!   program's folder), used by `install <path|url> --with-cartridge`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::Paths;
use crate::sandbox::{legacy, miner, probe::sha256_hex};

/// A package read into memory: its slug and every file (path inside the
/// package, bytes).
pub struct Package {
    pub slug: String,
    pub files: BTreeMap<String, Vec<u8>>,
}

fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut es: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    es.sort();
    for p in es {
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if name == ".git" {
            continue;
        }
        let meta = std::fs::symlink_metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("{}: symlinks aren't allowed in a package", p.display()));
        } else if meta.is_dir() {
            walk(&p, base, out)?;
        } else if meta.is_file() {
            let rel = p.strip_prefix(base).map_err(|_| "path outside the package".to_string())?.to_string_lossy().replace('\\', "/");
            out.insert(rel, std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?);
        }
    }
    Ok(())
}

/// Read a package folder (the one holding `manifest.json`).
pub fn read_dir(dir: &Path) -> Result<Package, String> {
    if !dir.join("manifest.json").is_file() {
        return Err(format!("{} is not a SkillBridge package (no manifest.json)", dir.display()));
    }
    let mut files = BTreeMap::new();
    walk(dir, dir, &mut files)?;
    let m: serde_json::Value = serde_json::from_slice(&files["manifest.json"]).map_err(|e| format!("manifest.json: {e}"))?;
    let slug = m.get("slug").and_then(|s| s.as_str()).unwrap_or("").to_string();
    let ok = !slug.is_empty() && slug.len() <= 64 && slug.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) && !slug.starts_with('.');
    if !ok {
        return Err(format!("{}: manifest.json has no usable slug", dir.display()));
    }
    Ok(Package { slug, files })
}

fn is_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://") || s.starts_with("git@") || s.starts_with("ssh://")
}

/// Resolve `src` (a local folder, or a git URL cloned shallow into
/// `<home>/tmp`) to a package. A repo may hold the package at its root or
/// under `packages/<slug>/` (the only one there).
pub fn fetch(paths: &Paths, src: &str) -> Result<Package, String> {
    if !is_url(src) {
        return read_dir(Path::new(src));
    }
    let tmp = paths.home.join("tmp").join(format!("pkg-{}", crate::cartridge::now_ms()));
    std::fs::create_dir_all(tmp.parent().unwrap_or(&tmp)).map_err(|e| e.to_string())?;
    let st = std::process::Command::new("git")
        .args(["clone", "--depth", "1", "--quiet", src])
        .arg(&tmp)
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .map_err(|e| format!("can't run git: {e}"))?;
    let res = if !st.success() {
        Err(format!("git clone {src} failed"))
    } else if tmp.join("manifest.json").is_file() {
        read_dir(&tmp)
    } else {
        let subs: Vec<PathBuf> = std::fs::read_dir(tmp.join("packages")).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.join("manifest.json").is_file()).collect()).unwrap_or_default();
        match subs.as_slice() {
            [one] => read_dir(one),
            [] => Err(format!("{src} holds no SkillBridge package (no manifest.json)")),
            _ => Err(format!("{src} holds several packages under packages/; clone it and install one folder")),
        }
    };
    let _ = std::fs::remove_dir_all(&tmp);
    res
}

/// Check every file the manifest and SHA256SUMS list against its bytes.
fn verify(slug: &str, files: &BTreeMap<String, Vec<u8>>) -> Result<usize, String> {
    let manifest = files.get("manifest.json").ok_or(format!("package `{slug}` has no manifest.json"))?;
    let m: serde_json::Value = serde_json::from_slice(manifest).map_err(|e| format!("{slug}/manifest.json: {e}"))?;
    let mut checked = 0;
    let listed = m.get("files").and_then(|f| f.as_object()).cloned().unwrap_or_default();
    for (rel, sha) in listed {
        let want = sha.as_str().unwrap_or("");
        let have = files.get(rel.as_str()).map(|b| sha256_hex(b)).ok_or(format!("{slug}: {rel} is listed in the manifest but missing"))?;
        if have != want {
            return Err(format!("{slug}: {rel} doesn't match its manifest sha256"));
        }
        checked += 1;
    }
    if let Some(sums) = files.get("unproven/SHA256SUMS") {
        for l in String::from_utf8_lossy(sums).lines().filter(|l| !l.trim().is_empty()) {
            let (sha, rel) = l.split_once("  ").ok_or(format!("{slug}: bad SHA256SUMS line"))?;
            let key = format!("unproven/{rel}");
            let have = files.get(key.as_str()).map(|b| sha256_hex(b)).ok_or(format!("{slug}: {key} is listed but missing"))?;
            if have != sha {
                return Err(format!("{slug}: {key} doesn't match SHA256SUMS"));
            }
            checked += 1;
        }
    }
    Ok(checked)
}

fn write_file(to: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(to, bytes)?;
    #[cfg(unix)]
    if to.extension().is_some_and(|e| e == "sh") {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

/// Install package `pkg` into the library: its skills (proven and
/// unproven) into `skills/`, the package itself into `packages/<slug>/`.
/// A skill already in the library is kept unless `force`.
pub fn install(paths: &Paths, pkg_in: &Package, force: bool, with_cartridge: bool) -> Result<String, String> {
    let (slug, files) = (pkg_in.slug.as_str(), &pkg_in.files);
    let checked = verify(slug, files)?;
    let skills = paths.library.join("skills");
    // Each skill of the package: name -> (proven, its files).
    type SkillFiles<'a> = (bool, Vec<(&'a str, &'a [u8])>);
    let mut pkg: BTreeMap<&str, SkillFiles> = BTreeMap::new();
    for (rel, bytes) in files {
        let (proven, rest) = match (rel.strip_prefix("skills/"), rel.strip_prefix("unproven/")) {
            (Some(r), _) => (true, r),
            (_, Some(r)) => (false, r),
            _ => continue,
        };
        let Some((name, inner)) = rest.split_once('/') else { continue };
        if inner != "SKILL.md" && !miner::skill_rel_ok(inner) {
            return Err(format!("{slug}: unsafe path {rel}"));
        }
        pkg.entry(name).or_insert_with(|| (proven, vec![])).1.push((inner, bytes.as_slice()));
    }
    let (mut added, mut kept) = (0, 0);
    for (name, (_, fs)) in &pkg {
        let dest = skills.join(name);
        if dest.exists() {
            if !force {
                kept += 1;
                continue;
            }
            std::fs::remove_dir_all(&dest).map_err(|e| format!("can't replace {}: {e}", dest.display()))?;
        }
        for (inner, bytes) in fs {
            write_file(&dest.join(inner), bytes).map_err(|e| format!("can't write {}: {e}", dest.join(inner).display()))?;
        }
        legacy::upgrade_skill(&dest);
        added += 1;
    }
    let pk = paths.library.join("packages").join(slug);
    for (rel, bytes) in files {
        if !rel.starts_with("recipe/") {
            write_file(&pk.join(rel), bytes).map_err(|e| format!("can't write {}: {e}", pk.join(rel).display()))?;
        }
    }
    let proven = pkg.values().filter(|(p, _)| *p).count();
    let mut lines = vec![format!("installed package `{slug}` ({checked} files checked against its manifest)")];
    lines.push(format!("  {proven} proven skill(s), {} unproven (`skillbridge prove --cartridge {slug}` verifies them here)", pkg.len() - proven));
    lines.push(format!("  {added} added to the library, {kept} already there (kept; --force replaces)"));
    if !with_cartridge && files.keys().any(|r| r.starts_with("recipe/")) {
        lines.push("  the program itself isn't fetched: install again with --with-cartridge to add it so its skills can run and be proved".to_string());
    }
    Ok(lines.join("\n"))
}

/// Fetch the package's program (its manifest's source) as a cartridge and
/// put its box recipe in place.
pub async fn install_cartridge(paths: &Paths, pkg: &Package) -> Result<String, String> {
    let (slug, files) = (pkg.slug.as_str(), &pkg.files);
    let m: serde_json::Value = serde_json::from_slice(files.get("manifest.json").ok_or("no manifest")?).map_err(|e| e.to_string())?;
    let c = m.get("cartridge").cloned().unwrap_or_default();
    let url = c.get("source_url").and_then(|v| v.as_str()).ok_or(format!("package `{slug}` names no source"))?;
    let url = if url.starts_with("http") || url.starts_with("git@") { url.to_string() } else { format!("https://{url}") };
    let st = super::studio(paths).map_err(|e| e.to_string())?;
    let dir = paths.cartridges.join(slug);
    let mut out = vec![];
    if st.manager.load(slug).is_err() {
        let r = st.import_repo_cartridge(&url).await.map_err(|e| format!("fetching {url} failed: {e}"))?;
        if r.slug != slug {
            return Err(format!("{url} imported as `{}`, not `{slug}`; its skills name `{slug}`", r.slug));
        }
        out.push(format!("fetched {url} into {}", dir.display()));
    } else {
        out.push(format!("program `{slug}` already installed at {}", dir.display()));
    }
    if let Some(pin) = c.get("commit").and_then(|v| v.as_str()) {
        out.push(format!("  the package's skills were proven against {slug} {} (commit {pin}); `skillbridge prove` checks them against your copy", c.get("version").and_then(|v| v.as_str()).unwrap_or("")));
    }
    // The box recipe: [sandbox] into workspace.toml, recipe files, run config.
    if let Some(sb) = files.get("recipe/sandbox.toml") {
        let ws = dir.join("workspace.toml");
        let text = std::fs::read_to_string(&ws).map_err(|e| format!("{}: {e}", ws.display()))?;
        let mut doc: toml::Value = toml::from_str(&text).map_err(|e| format!("{}: {e}", ws.display()))?;
        let recipe: toml::Value = toml::from_str(&String::from_utf8_lossy(sb)).map_err(|e| format!("recipe/sandbox.toml: {e}"))?;
        if let (Some(t), Some(s)) = (doc.as_table_mut(), recipe.get("sandbox")) {
            t.insert("sandbox".into(), s.clone());
        }
        std::fs::write(&ws, toml::to_string(&doc).map_err(|e| e.to_string())?).map_err(|e| format!("{}: {e}", ws.display()))?;
        out.push("  box recipe set ([sandbox] in workspace.toml)".into());
    }
    for (rel, bytes) in files {
        if let Some(r) = rel.strip_prefix("recipe/files/") {
            write_file(&dir.join(r), bytes).map_err(|e| e.to_string())?;
        }
    }
    if let Some(rc) = files.get("recipe/run-config.toml") {
        let to = paths.cartridges.join(".dos").join("run-config").join(format!("{slug}.toml"));
        write_file(&to, rc).map_err(|e| e.to_string())?;
        out.push(format!("  run config {}", to.display()));
    }
    Ok(out.join("\n"))
}
