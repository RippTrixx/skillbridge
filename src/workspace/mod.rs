//! Cartridge manager: every workspace is a folder under the workspaces root.
//!
//! ```text
//! workspaces/<slug>/
//!   workspace.toml      manifest (helpers, MCP apps, memory, settings)
//!   helpers/*.toml      helper definitions
//!   playbooks/*.md      SKILL.md-format playbooks
//!   state/              brand_voice.json, checkpoints.json, asset_graph.db, memory files
//! ```

pub mod manifest;
pub mod playbook;

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

pub use manifest::*;
pub use playbook::{slugify, Playbook};

use crate::{Error, Result};

pub const MANIFEST: &str = "workspace.toml";

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceSummary {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub icon: String,
}

/// A fully loaded workspace.
#[derive(Debug, Clone, Serialize)]
pub struct Workspace {
    pub slug: String,
    #[serde(skip)]
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub helpers: Vec<HelperDef>,
    pub playbooks: Vec<Playbook>,
}

impl Workspace {
    pub fn state_dir(&self) -> PathBuf {
        self.dir.join("state")
    }
}

#[derive(Debug, Clone)]
pub struct WorkspaceManager {
    root: PathBuf,
}

impl WorkspaceManager {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn dir(&self, slug: &str) -> Result<PathBuf> {
        if slug.is_empty() || slug.contains(['/', '\\', '.']) {
            return Err(Error::ws(format!("invalid workspace slug `{slug}`")));
        }
        Ok(self.root.join(slug))
    }

    pub fn list(&self) -> Result<Vec<WorkspaceSummary>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path().join(MANIFEST);
            if !path.is_file() {
                continue;
            }
            if let Ok(m) = read_manifest(&path) {
                out.push(WorkspaceSummary {
                    slug: entry.file_name().to_string_lossy().into_owned(),
                    name: m.workspace.name,
                    description: m.workspace.description,
                    icon: m.workspace.icon,
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    pub fn load(&self, slug: &str) -> Result<Workspace> {
        let dir = self.dir(slug)?;
        let manifest = read_manifest(&dir.join(MANIFEST))
            .map_err(|e| Error::ws(format!("cannot load `{slug}`: {e}")))?;
        let mut helpers = Vec::new();
        for h in &manifest.helpers {
            let p = dir.join("helpers").join(&h.file);
            match fs::read_to_string(&p) {
                Ok(s) => helpers.push(toml::from_str(&s)?),
                Err(_) => helpers.push(HelperDef { name: h.name.clone(), ..Default::default() }),
            }
        }
        let mut playbooks = Vec::new();
        let pdir = dir.join("playbooks");
        if pdir.is_dir() {
            let mut entries: Vec<_> = fs::read_dir(&pdir)?.filter_map(|e| e.ok()).collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("md") {
                    let id = p.file_stem().unwrap().to_string_lossy().into_owned();
                    match Playbook::parse(&id, &fs::read_to_string(&p)?) {
                        Ok(pb) => playbooks.push(pb),
                        // A cloned repo may carry its own playbooks/ folder in
                        // another format; skip those instead of failing to load.
                        Err(_) if manifest.cartridge.is_some() => {}
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        let pins = &manifest.settings.pinned_playbooks;
        let rank = |p: &Playbook| pins.iter().position(|x| *x == p.id).unwrap_or(usize::MAX);
        playbooks.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name)));
        Ok(Workspace { slug: slug.to_string(), dir, manifest, helpers, playbooks })
    }

    /// Create a new workspace, either empty or as a clone of `clone_from`.
    pub fn create(&self, name: &str, description: &str, clone_from: Option<&str>) -> Result<Workspace> {
        let slug = slugify(name);
        let dir = self.dir(&slug)?;
        if dir.exists() {
            return Err(Error::ws(format!("workspace `{slug}` already exists")));
        }
        match clone_from {
            Some(src) => {
                let src_dir = self.dir(src)?;
                if !src_dir.join(MANIFEST).is_file() {
                    return Err(Error::ws(format!("no workspace `{src}` to clone")));
                }
                copy_dir(&src_dir, &dir, &["asset_graph.db", ".git"])?;
                let mut m = read_manifest(&dir.join(MANIFEST))?;
                // A clone of a repo cartridge is a local fork: no upstream to sync.
                if let Some(c) = m.cartridge.as_mut() {
                    c.source_type = crate::cartridge::SourceType::Local;
                    c.source_url = String::new();
                }
                m.workspace.name = name.to_string();
                m.workspace.slug = slug.clone();
                if !description.is_empty() {
                    m.workspace.description = description.to_string();
                }
                write_manifest(&dir.join(MANIFEST), &m)?;
            }
            None => {
                for sub in ["helpers", "playbooks", "state"] {
                    fs::create_dir_all(dir.join(sub))?;
                }
                let m = Manifest {
                    workspace: WorkspaceMeta {
                        name: name.to_string(),
                        slug: slug.clone(),
                        description: description.to_string(),
                        icon: "box".into(),
                        boot_prompt: None,
                    },
                    helpers: vec![],
                    apps: vec![],
                    memory: vec![],
                    settings: Settings::default(),
                    cartridge: None,
                    sandbox: None,
                };
                write_manifest(&dir.join(MANIFEST), &m)?;
            }
        }
        self.load(&slug)
    }

    pub fn delete(&self, slug: &str) -> Result<()> {
        let dir = self.dir(slug)?;
        if !dir.join(MANIFEST).is_file() {
            return Err(Error::ws(format!("no workspace `{slug}`")));
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    pub fn update_meta(&self, slug: &str, name: &str, description: &str) -> Result<Workspace> {
        let path = self.dir(slug)?.join(MANIFEST);
        let mut m = read_manifest(&path)?;
        m.workspace.name = name.to_string();
        m.workspace.description = description.to_string();
        write_manifest(&path, &m)?;
        self.load(slug)
    }

    pub fn add_helper(&self, slug: &str, def: HelperDef, icon: &str) -> Result<Workspace> {
        let dir = self.dir(slug)?;
        let path = dir.join(MANIFEST);
        let mut m = read_manifest(&path)?;
        // Edit in place when the helper exists; new helpers in a repo
        // cartridge get the `repo-` prefix so git ignores them.
        let prefix = if m.cartridge.is_some() { "repo-" } else { "" };
        let file = m
            .helpers
            .iter()
            .find(|h| h.name == def.name)
            .map(|h| h.file.clone())
            .unwrap_or_else(|| format!("{prefix}{}.toml", slugify(&def.name)));
        fs::create_dir_all(dir.join("helpers"))?;
        fs::write(dir.join("helpers").join(&file), toml::to_string_pretty(&def)?)?;
        m.helpers.retain(|h| h.file != file && h.name != def.name);
        m.helpers.push(HelperRef { name: def.name.clone(), file, icon: icon.to_string() });
        write_manifest(&path, &m)?;
        self.load(slug)
    }

    pub fn remove_helper(&self, slug: &str, name: &str) -> Result<Workspace> {
        let dir = self.dir(slug)?;
        let path = dir.join(MANIFEST);
        let mut m = read_manifest(&path)?;
        if let Some(h) = m.helpers.iter().find(|h| h.name == name) {
            let _ = fs::remove_file(dir.join("helpers").join(&h.file));
        }
        m.helpers.retain(|h| h.name != name);
        write_manifest(&path, &m)?;
        self.load(slug)
    }

    pub fn upsert_app(&self, slug: &str, app: AppConfig) -> Result<Workspace> {
        let path = self.dir(slug)?.join(MANIFEST);
        let mut m = read_manifest(&path)?;
        match m.apps.iter_mut().find(|a| a.name == app.name) {
            Some(a) => *a = app,
            None => m.apps.push(app),
        }
        write_manifest(&path, &m)?;
        self.load(slug)
    }

    pub fn remove_app(&self, slug: &str, name: &str) -> Result<Workspace> {
        let path = self.dir(slug)?.join(MANIFEST);
        let mut m = read_manifest(&path)?;
        m.apps.retain(|a| a.name != name);
        write_manifest(&path, &m)?;
        self.load(slug)
    }

    pub fn save_playbook(&self, slug: &str, pb: &Playbook) -> Result<Workspace> {
        let dir = self.dir(slug)?.join("playbooks");
        fs::create_dir_all(&dir)?;
        let id = if pb.id.is_empty() { slugify(&pb.name) } else { pb.id.clone() };
        if id.is_empty() || id.contains(['/', '\\', '.']) {
            return Err(Error::ws("invalid playbook name"));
        }
        fs::write(dir.join(format!("{id}.md")), pb.render())?;
        self.load(slug)
    }

    pub fn delete_playbook(&self, slug: &str, id: &str) -> Result<Workspace> {
        let p = self.dir(slug)?.join("playbooks").join(format!("{id}.md"));
        fs::remove_file(p)?;
        self.load(slug)
    }

    /// Resolve a memory file path inside `state/`, refusing escapes.
    fn memory_path(&self, slug: &str, rel: &str) -> Result<PathBuf> {
        if rel.contains("..") || Path::new(rel).is_absolute() {
            return Err(Error::ws("memory path must stay inside the workspace"));
        }
        Ok(self.dir(slug)?.join("state").join(rel))
    }

    pub fn read_memory(&self, slug: &str, rel: &str) -> Result<String> {
        Ok(fs::read_to_string(self.memory_path(slug, rel)?)?)
    }

    /// Write a memory file; registers it in the manifest if it is new.
    pub fn edit_memory(&self, slug: &str, name: &str, rel: &str, content: &str) -> Result<Workspace> {
        let p = self.memory_path(slug, rel)?;
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&p, content)?;
        let mpath = self.dir(slug)?.join(MANIFEST);
        let mut m = read_manifest(&mpath)?;
        if !m.memory.iter().any(|x| x.path == rel) {
            m.memory.push(MemoryRef { name: name.to_string(), path: rel.to_string(), icon: "file".into() });
            write_manifest(&mpath, &m)?;
        }
        self.load(slug)
    }
}

pub fn read_manifest(path: &Path) -> Result<Manifest> {
    Ok(toml::from_str(&fs::read_to_string(path)?)?)
}

pub fn write_manifest(path: &Path, m: &Manifest) -> Result<()> {
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, toml::to_string_pretty(m)?)?;
    fs::rename(tmp, path)?;
    Ok(())
}

/// Recursive copy, skipping file names in `skip`.
pub fn copy_dir(src: &Path, dst: &Path, skip: &[&str]) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if skip.iter().any(|s| name == *s) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let ft = entry.file_type()?;
        if ft.is_dir() {
            copy_dir(&from, &to, skip)?;
        } else if ft.is_symlink() {
            // Keep links as links (repos use them for shared folders); a
            // link is never followed, so it can't pull in outside files.
            #[cfg(unix)]
            {
                let target = fs::read_link(&from)?;
                let _ = fs::remove_file(&to);
                std::os::unix::fs::symlink(target, &to)?;
            }
            #[cfg(not(unix))]
            if from.is_file() {
                fs::copy(&from, &to)?;
            }
        } else if ft.is_file() {
            fs::copy(&from, &to)?;
        }
        // Sockets, pipes and devices are skipped.
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mgr() -> (tempfile::TempDir, WorkspaceManager) {
        let t = tempfile::tempdir().unwrap();
        let m = WorkspaceManager::new(t.path().join("workspaces")).unwrap();
        (t, m)
    }

    #[test]
    fn crud_round_trip() {
        let (_t, m) = mgr();
        assert!(m.list().unwrap().is_empty());

        let ws = m.create("Content & Media", "clips", None).unwrap();
        assert_eq!(ws.slug, "content-media");
        assert_eq!(m.list().unwrap().len(), 1);
        assert!(m.create("Content & Media", "", None).is_err(), "duplicate refused");

        let ws = m
            .add_helper(
                "content-media",
                HelperDef { name: "Video Clipper".into(), description: "cuts".into(), ..Default::default() },
                "video",
            )
            .unwrap();
        assert_eq!(ws.helpers.len(), 1);
        assert_eq!(ws.manifest.helpers[0].file, "video-clipper.toml");

        let ws = m
            .upsert_app(
                "content-media",
                AppConfig {
                    name: "Video Engine".into(),
                    command: "builtin".into(),
                    args: vec!["video".into()],
                    env: Default::default(),
                    icon: "cog".into(),
                    ready_label: "Active".into(),
                    autostart: true,
                },
            )
            .unwrap();
        assert_eq!(ws.manifest.apps.len(), 1);

        let pb = Playbook {
            name: "YouTube to Shorts".into(),
            description: "d".into(),
            triggers: vec!["shorts".into()],
            id: String::new(),
            body: "# Steps\n".into(),
        };
        let ws = m.save_playbook("content-media", &pb).unwrap();
        assert_eq!(ws.playbooks[0].id, "youtube-to-shorts");

        let ws = m.edit_memory("content-media", "Brand Voice & Notes", "memory/brand.md", "calm").unwrap();
        assert_eq!(ws.manifest.memory.len(), 1);
        assert_eq!(m.read_memory("content-media", "memory/brand.md").unwrap(), "calm");
        assert!(m.read_memory("content-media", "../workspace.toml").is_err());

        let ws = m.update_meta("content-media", "Content & Media", "renamed").unwrap();
        assert_eq!(ws.manifest.workspace.description, "renamed");

        let ws = m.remove_helper("content-media", "Video Clipper").unwrap();
        assert!(ws.helpers.is_empty());

        m.delete("content-media").unwrap();
        assert!(m.list().unwrap().is_empty());
    }

    #[test]
    fn clone_copies_everything_but_db() {
        let (_t, m) = mgr();
        m.create("Base", "", None).unwrap();
        m.edit_memory("base", "Notes", "notes.md", "hi").unwrap();
        std::fs::write(m.root().join("base/state/asset_graph.db"), b"x").unwrap();
        let c = m.create("Base Copy", "copy", Some("base")).unwrap();
        assert_eq!(c.manifest.workspace.name, "Base Copy");
        assert_eq!(c.manifest.workspace.slug, "base-copy");
        assert_eq!(m.read_memory("base-copy", "notes.md").unwrap(), "hi");
        assert!(!m.root().join("base-copy/state/asset_graph.db").exists());
        assert!(m.create("X", "", Some("missing")).is_err());
    }

    #[test]
    fn rejects_bad_slugs() {
        let (_t, m) = mgr();
        assert!(m.load("../etc").is_err());
        assert!(m.load("").is_err());
    }
}
