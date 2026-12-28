//! The console-style launcher: hero spotlight data for the focused cartridge
//! and a "last played" index kept outside the cartridges (so repo cartridges
//! stay clean under git).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{dir_size, preview_path, SourceType};
use crate::kernel::autopilot::{ApprovalItem, ApprovalStore};
use crate::workspace::WorkspaceManager;
use crate::Result;

pub const INDEX_FILE: &str = ".launcher.json";

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct LauncherIndex {
    #[serde(default)]
    pub last_played: BTreeMap<String, u64>,
}

impl LauncherIndex {
    pub fn load(root: &Path) -> Self {
        fs::read_to_string(root.join(INDEX_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }
    pub fn touch(root: &Path, slug: &str) -> Result<u64> {
        let mut i = Self::load(root);
        let now = super::now_ms();
        i.last_played.insert(slug.to_string(), now);
        fs::write(root.join(INDEX_FILE), serde_json::to_string_pretty(&i)?)?;
        Ok(now)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HeroSummary {
    pub slug: String,
    pub title: String,
    pub version: String,
    pub description: String,
    pub source_type: SourceType,
    pub has_preview: bool,
    pub icon: String,
    pub playbook_count: usize,
    pub helper_count: usize,
    pub mcp_count: usize,
    pub memory_count: usize,
    pub state_bytes: u64,
    pub state_size_human: String,
    pub last_played_at: u64,
    /// Approved deliverables plus files in state/outputs.
    pub ready_count: usize,
    pub awaiting_count: usize,
    pub recent_deliverables: Vec<ApprovalItem>,
}

pub fn human_bytes(b: u64) -> String {
    match b {
        b if b >= 1_000_000_000 => format!("{:.1} GB", b as f64 / 1e9),
        b if b >= 1_000_000 => format!("{:.1} MB", b as f64 / 1e6),
        b if b >= 1_000 => format!("{} KB", b / 1_000),
        b => format!("{b} B"),
    }
}

pub fn hero_summary(mgr: &WorkspaceManager, slug: &str) -> Result<HeroSummary> {
    let ws = mgr.load(slug)?;
    let meta = ws.manifest.cartridge.as_ref();
    let state = ws.state_dir();
    let approvals = ApprovalStore::open(&state)?;
    let outputs = fs::read_dir(state.join("outputs")).map(|rd| rd.filter_map(|e| e.ok()).filter(|e| e.path().is_file()).count()).unwrap_or(0);
    let state_bytes = dir_size(&state);
    Ok(HeroSummary {
        slug: slug.to_string(),
        title: ws.manifest.workspace.name.clone(),
        version: meta.map(|m| m.version.clone()).filter(|v| !v.is_empty()).unwrap_or_else(|| "v1.0".into()),
        description: ws.manifest.workspace.description.clone(),
        source_type: meta.map(|m| m.source_type).unwrap_or_default(),
        has_preview: preview_path(&ws.dir, meta).is_some(),
        icon: ws.manifest.workspace.icon.clone(),
        playbook_count: ws.playbooks.len(),
        helper_count: ws.helpers.len(),
        mcp_count: ws.manifest.apps.len(),
        memory_count: ws.manifest.memory.len(),
        state_bytes,
        state_size_human: human_bytes(state_bytes),
        last_played_at: LauncherIndex::load(mgr.root()).last_played.get(slug).copied().unwrap_or(0),
        ready_count: approvals.approved_count() + outputs,
        awaiting_count: approvals.pending_count(),
        recent_deliverables: approvals.recent(3),
    })
}

/// A flat listing of a cartridge's files for the Dev View inspector.
#[derive(Debug, Clone, Serialize)]
pub struct FileNode {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub depth: usize,
}

pub fn list_files(mgr: &WorkspaceManager, slug: &str) -> Result<Vec<FileNode>> {
    let ws = mgr.load(slug)?;
    let mut out = Vec::new();
    walk(&ws.dir, &ws.dir, 0, &mut out);
    Ok(out)
}

fn walk(base: &Path, dir: &Path, depth: usize, out: &mut Vec<FileNode>) {
    const SKIP: &[&str] = &[".git", "node_modules", "target", ".venv", "__pycache__", ".cartridge_preview"];
    if depth > 3 || out.len() > 400 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
    // Folders first, then files, each alphabetical.
    entries.sort_by_key(|e| (!e.path().is_dir(), e.file_name()));
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        if SKIP.contains(&name.as_str()) || name.ends_with(".tmp") {
            continue;
        }
        let p = e.path();
        let rel = p.strip_prefix(base).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or(name);
        let is_dir = p.is_dir();
        out.push(FileNode { path: rel, is_dir, size: if is_dir { 0 } else { e.metadata().map(|m| m.len()).unwrap_or(0) }, depth });
        if is_dir {
            walk(base, &p, depth + 1, out);
        }
    }
}
