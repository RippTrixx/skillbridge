//! Autopilot: the consumer layer over the same kernel.
//!
//! Every finished run drops its deliverables into an approval inbox
//! (`state/approvals.json`). The User View shows only that inbox; the Dev View
//! keeps seeing every step and JSON-RPC syscall. A watch folder
//! (`state/inbox/`) can start runs on its own when new files land.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{now_ms, Kernel, KernelEvent, Step, StepStatus};
use crate::state::Asset;
use crate::{Error, Result};

pub const APPROVALS_FILE: &str = "approvals.json";
pub const AUTOPILOT_FILE: &str = "autopilot.json";
pub const WATCH_DIR: &str = "inbox";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Tweaked,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApprovalItem {
    pub id: String,
    pub cartridge_id: String,
    pub title: String,
    /// Path relative to the cartridge's `state/` (the UI draws a styled
    /// thumbnail when the file is not an image or does not exist yet).
    #[serde(default)]
    pub preview_path: Option<String>,
    pub summary: String,
    pub status: ApprovalStatus,
    /// video | text | command | file
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub duration: Option<String>,
    #[serde(default)]
    pub feedback: Option<String>,
    #[serde(default)]
    pub revision: u32,
    /// The prompt that produced it (re-used by Redo).
    #[serde(default)]
    pub prompt: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ApprovalStore {
    #[serde(skip)]
    path: PathBuf,
    pub items: Vec<ApprovalItem>,
}

impl ApprovalStore {
    pub fn open(state_dir: &Path) -> Result<Self> {
        let path = state_dir.join(APPROVALS_FILE);
        let mut s: ApprovalStore = match fs::read_to_string(&path) {
            Ok(t) => serde_json::from_str(&t).unwrap_or_default(),
            Err(_) => ApprovalStore::default(),
        };
        s.path = path;
        Ok(s)
    }

    pub fn save(&self) -> Result<()> {
        if let Some(p) = self.path.parent() {
            fs::create_dir_all(p)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        fs::rename(tmp, &self.path)?;
        Ok(())
    }

    /// Pending first (newest first), then the most recent decisions.
    pub fn inbox(&self) -> Vec<ApprovalItem> {
        let mut pending: Vec<_> = self.items.iter().filter(|i| i.status == ApprovalStatus::Pending).cloned().collect();
        pending.sort_by_key(|i| std::cmp::Reverse(i.created_at));
        let mut done: Vec<_> = self.items.iter().filter(|i| i.status == ApprovalStatus::Approved).cloned().collect();
        done.sort_by_key(|i| std::cmp::Reverse(i.updated_at));
        pending.extend(done.into_iter().take(12));
        pending
    }

    pub fn pending_count(&self) -> usize {
        self.items.iter().filter(|i| i.status == ApprovalStatus::Pending).count()
    }

    pub fn approved_count(&self) -> usize {
        self.items.iter().filter(|i| i.status == ApprovalStatus::Approved).count()
    }

    /// Latest deliverables of any status except rejected/tweaked originals.
    pub fn recent(&self, n: usize) -> Vec<ApprovalItem> {
        let mut v: Vec<_> = self
            .items
            .iter()
            .filter(|i| matches!(i.status, ApprovalStatus::Pending | ApprovalStatus::Approved))
            .cloned()
            .collect();
        v.sort_by_key(|i| std::cmp::Reverse(i.created_at));
        v.truncate(n);
        v
    }

    fn get_mut(&mut self, id: &str) -> Result<&mut ApprovalItem> {
        self.items.iter_mut().find(|i| i.id == id).ok_or_else(|| Error::Other(format!("no deliverable `{id}`")))
    }
}

/// `state/autopilot.json`: the watch-folder switch and which files it saw.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AutopilotSettings {
    #[serde(default)]
    pub watch_enabled: bool,
    #[serde(default)]
    pub seen: BTreeSet<String>,
}

impl AutopilotSettings {
    pub fn load(state_dir: &Path) -> Self {
        fs::read_to_string(state_dir.join(AUTOPILOT_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }
    pub fn save(&self, state_dir: &Path) -> Result<()> {
        fs::write(state_dir.join(AUTOPILOT_FILE), serde_json::to_string_pretty(self)?)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WatchStatus {
    pub enabled: bool,
    pub path: String,
}

/// Files in the watch folder that have not started a run yet.
pub fn new_watch_files(state_dir: &Path, settings: &AutopilotSettings) -> Vec<String> {
    let dir = state_dir.join(WATCH_DIR);
    let Ok(rd) = fs::read_dir(&dir) else { return vec![] };
    let mut v: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.') && !settings.seen.contains(n))
        .collect();
    v.sort();
    v
}

fn short_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!("d{:x}{:02x}", now_ms(), SEQ.fetch_add(1, Ordering::Relaxed) % 256)
}

/// What a run hands to the inbox.
pub struct NewDeliverable {
    pub title: String,
    pub summary: String,
    pub kind: &'static str,
    pub preview_path: Option<String>,
    pub duration: Option<String>,
    pub prompt: String,
}

impl Kernel {
    async fn cartridge_id(&self) -> Option<String> {
        self.mounted.lock().await.as_ref().map(|m| m.ws.slug.clone())
    }

    /// Add a finished deliverable to the approval inbox and announce it.
    pub async fn add_deliverable(&self, d: NewDeliverable) -> Result<ApprovalItem> {
        self.add_deliverable_rev(d, 0).await
    }

    async fn add_deliverable_rev(&self, d: NewDeliverable, revision: u32) -> Result<ApprovalItem> {
        let Some(cartridge_id) = self.cartridge_id().await else {
            return Err(Error::ws("no workspace mounted"));
        };
        let now = now_ms();
        let item = ApprovalItem {
            id: short_id(),
            cartridge_id,
            title: d.title,
            preview_path: d.preview_path,
            summary: d.summary,
            status: ApprovalStatus::Pending,
            kind: d.kind.into(),
            duration: d.duration,
            feedback: None,
            revision,
            prompt: d.prompt,
            created_at: now,
            updated_at: now,
        };
        {
            let mut m = self.mounted.lock().await;
            let m = m.as_mut().ok_or_else(|| Error::ws("no workspace mounted"))?;
            m.state.approvals.items.push(item.clone());
            m.state.approvals.save()?;
        }
        self.emit(KernelEvent::DeliverableReady(item.clone()));
        Ok(item)
    }

    pub async fn approval_inbox(&self) -> Vec<ApprovalItem> {
        self.mounted.lock().await.as_ref().map(|m| m.state.approvals.inbox()).unwrap_or_default()
    }

    async fn update_item(&self, id: &str, f: impl FnOnce(&mut ApprovalItem)) -> Result<ApprovalItem> {
        let mut m = self.mounted.lock().await;
        let m = m.as_mut().ok_or_else(|| Error::ws("no workspace mounted"))?;
        let it = m.state.approvals.get_mut(id)?;
        f(it);
        it.updated_at = now_ms();
        let out = it.clone();
        m.state.approvals.save()?;
        if out.status == ApprovalStatus::Approved {
            // The approved deliverable becomes a final output in the asset graph.
            let _ = m.state.graph.put(&Asset {
                id: format!("approved:{}", out.id),
                kind: format!("approved-{}", out.kind),
                path: out.preview_path.clone().unwrap_or_else(|| format!("outputs/{}", out.id)),
                meta: json!({"title": out.title, "revision": out.revision}),
                created_at: now_ms(),
            });
        }
        Ok(out)
    }

    /// Approve: commit to the final output (and, for publish-type cartridges,
    /// the publish step reads approved assets from the graph).
    pub async fn approve_deliverable(&self, id: &str) -> Result<ApprovalItem> {
        let it = self.update_item(id, |i| i.status = ApprovalStatus::Approved).await?;
        self.log(format!("Approved: {}", it.title));
        self.emit(KernelEvent::ApprovalUpdated(it.clone()));
        Ok(it)
    }

    /// Tweak: keep the original as `tweaked`, re-run just this item with the
    /// plain-English feedback, and queue the revision for approval.
    pub async fn tweak_deliverable(self: &Arc<Self>, id: &str, feedback: &str) -> Result<ApprovalItem> {
        let feedback = feedback.trim();
        if feedback.is_empty() {
            return Err(Error::Other("tell me what to change".into()));
        }
        let old = self
            .update_item(id, |i| {
                i.status = ApprovalStatus::Tweaked;
                i.feedback = Some(feedback.to_string());
            })
            .await?;
        self.emit(KernelEvent::ApprovalUpdated(old.clone()));
        self.revise(&old, Some(feedback)).await
    }

    /// Redo: reject the item and regenerate it from its original prompt.
    pub async fn redo_deliverable(self: &Arc<Self>, id: &str) -> Result<ApprovalItem> {
        let old = self.update_item(id, |i| i.status = ApprovalStatus::Rejected).await?;
        self.emit(KernelEvent::ApprovalUpdated(old.clone()));
        self.revise(&old, None).await
    }

    async fn revise(self: &Arc<Self>, old: &ApprovalItem, feedback: Option<&str>) -> Result<ApprovalItem> {
        let step_id = format!("rev-{}-{}", old.id, old.revision + 1);
        let title = match feedback {
            Some(f) => format!("Tweaking {}: {f}", old.title),
            None => format!("Regenerating {}", old.title),
        };
        let mut step = Step {
            id: step_id,
            ts: now_ms(),
            title,
            detail: old.prompt.clone(),
            status: StepStatus::Running,
            kind: "revision".into(),
            params: json!({"deliverable": old.id, "feedback": feedback, "revision": old.revision + 1}),
            processing: None,
            preview: None,
        };
        self.emit(KernelEvent::Step(step.clone()));
        self.pause().await;
        step.status = StepStatus::Done;
        self.emit(KernelEvent::Step(step));
        let summary = match feedback {
            Some(f) => format!("Revised per your note: \"{f}\""),
            None => "Fresh take from the same source".to_string(),
        };
        let base = old.title.split(" (rev").next().unwrap_or(&old.title).to_string();
        self.add_deliverable_rev(
            NewDeliverable {
                title: format!("{base} (rev {})", old.revision + 1),
                summary,
                kind: match old.kind.as_str() {
                    "video" => "video",
                    "command" => "command",
                    "file" => "file",
                    _ => "text",
                },
                preview_path: old.preview_path.clone(),
                duration: old.duration.clone(),
                prompt: old.prompt.clone(),
            },
            old.revision + 1,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_orders_pending_first_and_persists() {
        let t = tempfile::tempdir().unwrap();
        let mut s = ApprovalStore::open(t.path()).unwrap();
        let mk = |id: &str, st, at| ApprovalItem {
            id: id.into(),
            cartridge_id: "c".into(),
            title: id.into(),
            preview_path: None,
            summary: String::new(),
            status: st,
            kind: "video".into(),
            duration: None,
            feedback: None,
            revision: 0,
            prompt: String::new(),
            created_at: at,
            updated_at: at,
        };
        s.items = vec![mk("a", ApprovalStatus::Approved, 1), mk("b", ApprovalStatus::Pending, 2), mk("c", ApprovalStatus::Rejected, 3), mk("d", ApprovalStatus::Pending, 4)];
        s.save().unwrap();
        let s = ApprovalStore::open(t.path()).unwrap();
        let ids: Vec<_> = s.inbox().into_iter().map(|i| i.id).collect();
        assert_eq!(ids, vec!["d", "b", "a"]);
        assert_eq!(s.pending_count(), 2);
    }

    #[test]
    fn watch_folder_reports_only_unseen_files() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join(WATCH_DIR)).unwrap();
        fs::write(t.path().join(WATCH_DIR).join("a.mp4"), b"x").unwrap();
        fs::write(t.path().join(WATCH_DIR).join("b.mp4"), b"x").unwrap();
        let mut s = AutopilotSettings::default();
        s.seen.insert("a.mp4".into());
        assert_eq!(new_watch_files(t.path(), &s), vec!["b.mp4"]);
    }
}
