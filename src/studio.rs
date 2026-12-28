//! `Studio` ties the four modules together. The Tauri commands are thin
//! wrappers over these methods, and the integration tests drive it directly.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, Mutex};

use crate::cartridge;
use crate::kernel::autopilot::{self, ApprovalItem, AutopilotSettings, WatchStatus};
use crate::kernel::{EventSink, Kernel, KernelCommand, KernelEvent, ModelOption, Router, TokenBudget};
use crate::mcp_bus::{AppStatus, Supervisor, SupervisorEvent};
use crate::state::{Asset, Checkpoint, WorkspaceState};
use crate::workspace::{AppConfig, HelperDef, Playbook, Workspace, WorkspaceManager, WorkspaceSummary};
use crate::{Error, Result};

pub struct StudioConfig {
    pub workspaces_root: PathBuf,
    pub builtin_exe: PathBuf,
    pub builtin_args: Vec<String>,
    pub pace: Duration,
}

pub struct Studio {
    pub manager: WorkspaceManager,
    pub supervisor: Arc<Supervisor>,
    pub kernel: Arc<Kernel>,
    commands: mpsc::UnboundedSender<KernelCommand>,
    mounted_slug: Mutex<Option<String>>,
    pub sandbox: Arc<crate::sandbox::SandboxManager>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub workspaces: Vec<WorkspaceSummary>,
    pub mounted: Option<Workspace>,
    pub apps: BTreeMap<String, AppStatus>,
    pub models: Vec<ModelOption>,
    pub selected_model: String,
    pub budget: TokenBudget,
    pub recent_saves: Vec<Asset>,
    pub checkpoints: Vec<Checkpoint>,
}

impl Studio {
    /// Must be called inside a tokio runtime.
    pub fn new(
        cfg: StudioConfig,
        sink: EventSink,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<SupervisorEvent>)> {
        let manager = WorkspaceManager::new(&cfg.workspaces_root)?;
        let sandbox = crate::sandbox::SandboxManager::new(&manager, sink.clone());
        sandbox.spawn_reaper();
        let (supervisor, sup_events) = Supervisor::new(cfg.builtin_exe, cfg.builtin_args);
        let kernel = Kernel::new(Router::with_defaults(), supervisor.clone(), sink, cfg.pace);
        let commands = kernel.spawn();
        Ok((Arc::new(Self { manager, supervisor, kernel, commands, mounted_slug: Mutex::new(None), sandbox }), sup_events))
    }

    pub async fn mounted_slug(&self) -> Option<String> {
        self.mounted_slug.lock().await.clone()
    }

    async fn require_mounted(&self) -> Result<String> {
        self.mounted_slug().await.ok_or_else(|| Error::ws("no workspace mounted"))
    }

    /// Hot-swap: unmount whatever is mounted, then load + start the new one.
    pub async fn mount(&self, slug: &str) -> Result<Workspace> {
        let ws = self.manager.load(slug)?;
        self.unmount().await;
        let state = WorkspaceState::open(&ws.state_dir())?;
        self.supervisor.set_cwd(Some(ws.dir.clone())).await;
        self.kernel.mount(ws.clone(), state).await?;
        *self.mounted_slug.lock().await = Some(slug.to_string());
        self.kernel.log(format!("Mounted workspace {}", ws.manifest.workspace.name));
        self.supervisor.start_all(&ws.manifest.apps).await;
        Ok(ws)
    }

    /// Stop every MCP server and drop the kernel's context.
    pub async fn unmount(&self) {
        let prev = self.mounted_slug.lock().await.take();
        self.supervisor.stop_all().await;
        self.supervisor.set_cwd(None).await;
        self.kernel.unmount().await;
        if let Some(p) = prev {
            self.kernel.log(format!("Unmounted workspace {p}"));
        }
    }

    /// Reload the mounted workspace's definition into the kernel (after edits)
    /// without restarting its MCP servers.
    async fn refresh(&self, slug: &str) -> Result<Workspace> {
        let ws = self.manager.load(slug)?;
        if self.mounted_slug().await.as_deref() == Some(slug) {
            if let Some(m) = self.kernel.mounted.lock().await.as_mut() {
                m.ws = ws.clone();
            }
        }
        Ok(ws)
    }

    pub async fn snapshot(&self) -> Result<Snapshot> {
        let (recent_saves, checkpoints, mounted) = {
            let m = self.kernel.mounted.lock().await;
            match m.as_ref() {
                Some(m) => (m.state.graph.recent(8)?, m.state.checkpoints.steps.clone(), Some(m.ws.clone())),
                None => (vec![], vec![], None),
            }
        };
        let r = self.kernel.router.lock().await;
        Ok(Snapshot {
            workspaces: self.manager.list()?,
            mounted,
            apps: self.supervisor.statuses().await,
            models: r.options(),
            selected_model: r.selected().to_string(),
            budget: *self.kernel.budget.lock().await,
            recent_saves,
            checkpoints,
        })
    }

    pub fn run_prompt(&self, prompt: &str) -> Result<()> {
        self.commands
            .send(KernelCommand::Run { prompt: prompt.to_string() })
            .map_err(|_| Error::Other("kernel stopped".into()))
    }

    pub fn cancel(&self) {
        let _ = self.commands.send(KernelCommand::Cancel);
    }

    pub async fn set_model(&self, id: &str) -> Result<()> {
        if self.kernel.router.lock().await.select(id) {
            self.kernel.log(format!("Model set to {id}"));
            Ok(())
        } else {
            Err(Error::Other(format!("unknown model `{id}`")))
        }
    }

    pub async fn create_workspace(&self, name: &str, description: &str, clone_from: Option<&str>) -> Result<Workspace> {
        let ws = self.manager.create(name, description, clone_from)?;
        self.kernel.log(match clone_from {
            Some(src) => format!("Created workspace {name} (cloned from {src})"),
            None => format!("Created workspace {name}"),
        });
        Ok(ws)
    }

    pub async fn update_workspace(&self, name: &str, description: &str) -> Result<Workspace> {
        let slug = self.require_mounted().await?;
        self.manager.update_meta(&slug, name, description)?;
        self.refresh(&slug).await
    }

    pub async fn add_helper(&self, def: HelperDef, icon: &str) -> Result<Workspace> {
        let slug = self.require_mounted().await?;
        let name = def.name.clone();
        let ep = def.params.get("command").and_then(|c| c.as_str()).map(|command| cartridge::Entrypoint {
            name: def.name.clone(),
            command: command.to_string(),
            description: def.description.clone(),
            kind: def.params.get("kind").and_then(|k| k.as_str()).unwrap_or("shell").to_string(),
        });
        let ws = self.manager.add_helper(&slug, def, icon)?;
        if ws.manifest.cartridge.is_some() {
            cartridge::record_entrypoint(&ws.dir, &name, ep)?;
        }
        self.kernel.log(format!("Saved helper {name}"));
        self.refresh(&slug).await
    }

    pub async fn remove_helper(&self, name: &str) -> Result<Workspace> {
        let slug = self.require_mounted().await?;
        let ws = self.manager.remove_helper(&slug, name)?;
        if ws.manifest.cartridge.is_some() {
            cartridge::record_entrypoint(&ws.dir, name, None)?;
        }
        self.refresh(&slug).await
    }

    /// Save the app to workspace.toml and (re)start its MCP server now.
    pub async fn connect_mcp_app(&self, app: AppConfig) -> Result<Workspace> {
        let slug = self.require_mounted().await?;
        self.manager.upsert_app(&slug, app.clone())?;
        if let Err(e) = self.supervisor.start(&app).await {
            self.kernel.log(format!("{} failed to start: {e}", app.name));
        }
        self.refresh(&slug).await
    }

    pub async fn disconnect_mcp_app(&self, name: &str) -> Result<Workspace> {
        let slug = self.require_mounted().await?;
        self.supervisor.stop(name).await;
        self.manager.remove_app(&slug, name)?;
        self.refresh(&slug).await
    }

    pub async fn save_playbook(&self, pb: Playbook) -> Result<Workspace> {
        let slug = self.require_mounted().await?;
        let name = pb.name.clone();
        self.manager.save_playbook(&slug, &pb)?;
        self.kernel.log(format!("Saved playbook {name}"));
        self.refresh(&slug).await
    }

    pub async fn read_memory(&self, path: &str) -> Result<String> {
        let slug = self.require_mounted().await?;
        self.manager.read_memory(&slug, path)
    }

    pub async fn edit_memory(&self, name: &str, path: &str, content: &str) -> Result<Workspace> {
        let slug = self.require_mounted().await?;
        self.manager.edit_memory(&slug, name, path, content)?;
        self.kernel.log(format!("Saved memory {name}"));
        // brand_voice.json edits take effect immediately.
        if path == "brand_voice.json" {
            if let Some(m) = self.kernel.mounted.lock().await.as_mut() {
                m.state.brand_voice = serde_json::from_str(content)?;
            }
        }
        self.refresh(&slug).await
    }

    pub async fn update_step_params(&self, step_id: &str, params: Value) -> Result<Value> {
        self.kernel.update_step_params(step_id, params).await
    }

    // ------------------------------------------------------- cartridge library

    pub async fn library(&self) -> Result<cartridge::Library> {
        cartridge::library(&self.manager)
    }

    pub async fn import_repo_cartridge(&self, url: &str) -> Result<cartridge::ImportResult> {
        self.kernel.log(format!("Importing cartridge from {url}"));
        let r = cartridge::import_repo_cartridge(&self.manager, url).await?;
        self.kernel.log(format!(
            "Installed cartridge {} ({} helpers, preview {})",
            r.manifest.cartridge.name,
            r.manifest.entrypoints.len(),
            if r.preview_found { "found" } else { "none" }
        ));
        Ok(r)
    }

    pub async fn sync_repo_cartridge(&self, slug: &str) -> Result<cartridge::SyncResult> {
        let r = cartridge::sync_repo_cartridge(&self.manager, slug).await?;
        self.kernel.log(format!("Synced {slug}: {}", r.message));
        self.refresh(slug).await?;
        Ok(r)
    }

    pub async fn cartridge_config(&self, slug: &str) -> Result<String> {
        cartridge::read_config(&self.manager, slug)
    }

    pub async fn save_cartridge_config(&self, slug: &str, text: &str) -> Result<Workspace> {
        cartridge::repo_importer::save_cartridge_config(&self.manager, slug, text).await?;
        self.kernel.log(format!("Saved cartridge config for {slug}"));
        self.refresh(slug).await
    }

    pub async fn cartridge_preview(&self, slug: &str) -> Result<Option<String>> {
        if let Some(p) = cartridge::preview_data_url(&self.manager, slug)? {
            return Ok(Some(p));
        }
        if cartridge::ensure_cover(&self.manager, slug).await.unwrap_or(false) {
            return cartridge::preview_data_url(&self.manager, slug);
        }
        Ok(None)
    }

    pub async fn export_cartridge(&self, slug: &str, out_dir: Option<PathBuf>) -> Result<String> {
        let dir = out_dir.unwrap_or_else(|| cartridge::default_export_dir(self.manager.root()));
        let p = cartridge::export(&self.manager, slug, &dir)?;
        self.kernel.log(format!("Exported {}", p.display()));
        Ok(p.to_string_lossy().into_owned())
    }

    pub async fn remove_cartridge(&self, slug: &str) -> Result<()> {
        if self.mounted_slug().await.as_deref() == Some(slug) {
            return Err(Error::ws("unmount this cartridge before removing it"));
        }
        cartridge::remove(&self.manager, slug)?;
        self.kernel.log(format!("Removed cartridge {slug}"));
        Ok(())
    }

    // ------------------------------------------------------------ launcher

    pub async fn hero_summary(&self, slug: &str) -> Result<cartridge::launcher::HeroSummary> {
        cartridge::launcher::hero_summary(&self.manager, slug)
    }

    /// Console-style launch: unmount the old cartridge, mount the new one,
    /// stream boot-stage progress, and stamp "last played".
    pub async fn launch_cartridge(&self, slug: &str) -> Result<Workspace> {
        let stage = |stage: &str, pct: u8| {
            self.kernel.emit(KernelEvent::Launch { slug: slug.to_string(), stage: stage.to_string(), pct });
        };
        stage("Unmounting previous cartridge...", 10);
        if self.mounted_slug().await.as_deref() != Some(slug) {
            self.unmount().await;
        }
        stage("Loading Playbooks...", 35);
        let ws = self.manager.load(slug)?;
        stage("Connecting MCP Tools...", 60);
        let ws = if self.mounted_slug().await.as_deref() == Some(slug) { ws } else { self.mount(slug).await? };
        stage("Save Data Restored", 100);
        cartridge::launcher::LauncherIndex::touch(self.manager.root(), slug)?;
        Ok(ws)
    }

    pub async fn list_cartridge_files(&self, slug: &str) -> Result<Vec<cartridge::launcher::FileNode>> {
        cartridge::launcher::list_files(&self.manager, slug)
    }

    // ----------------------------------------------------------- autopilot

    pub async fn approval_inbox(&self) -> Vec<ApprovalItem> {
        self.kernel.approval_inbox().await
    }

    pub async fn approve_deliverable(&self, id: &str) -> Result<ApprovalItem> {
        self.kernel.approve_deliverable(id).await
    }

    pub async fn tweak_deliverable(&self, id: &str, feedback: &str) -> Result<ApprovalItem> {
        self.kernel.tweak_deliverable(id, feedback).await
    }

    pub async fn redo_deliverable(&self, id: &str) -> Result<ApprovalItem> {
        self.kernel.redo_deliverable(id).await
    }

    pub async fn watch_status(&self) -> Result<WatchStatus> {
        let slug = self.require_mounted().await?;
        let state = self.manager.load(&slug)?.state_dir();
        let s = AutopilotSettings::load(&state);
        Ok(WatchStatus { enabled: s.watch_enabled, path: state.join(autopilot::WATCH_DIR).to_string_lossy().into_owned() })
    }

    /// Turn the watch folder on/off. Files already there count as seen, so
    /// switching it on never replays old drops.
    pub async fn set_watch_folder(&self, enabled: bool) -> Result<WatchStatus> {
        let slug = self.require_mounted().await?;
        let state = self.manager.load(&slug)?.state_dir();
        std::fs::create_dir_all(state.join(autopilot::WATCH_DIR))?;
        let mut s = AutopilotSettings::load(&state);
        s.watch_enabled = enabled;
        if enabled {
            let pending = autopilot::new_watch_files(&state, &s);
            s.seen.extend(pending);
        }
        s.save(&state)?;
        self.kernel.log(format!("Watch folder {}", if enabled { "on" } else { "off" }));
        self.watch_status().await
    }

    /// Copy dropped files into the watch folder; returns their names there.
    pub async fn ingest_files(&self, paths: &[String]) -> Result<Vec<String>> {
        let slug = self.require_mounted().await?;
        let inbox = self.manager.load(&slug)?.state_dir().join(autopilot::WATCH_DIR);
        std::fs::create_dir_all(&inbox)?;
        let mut names = Vec::new();
        for p in paths {
            let src = PathBuf::from(p);
            if !src.is_file() {
                continue;
            }
            let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            std::fs::copy(&src, inbox.join(&name))?;
            names.push(name);
        }
        Ok(names)
    }

    /// One poll of the watch folder: start a run for each new file.
    /// Returns how many runs it started. The desktop shell calls this every
    /// few seconds, whether or not the window is visible.
    pub async fn poll_watch_folder(&self) -> Result<usize> {
        let Some(slug) = self.mounted_slug().await else { return Ok(0) };
        let ws = self.manager.load(&slug)?;
        let state = ws.state_dir();
        let mut s = AutopilotSettings::load(&state);
        if !s.watch_enabled {
            return Ok(0);
        }
        let files = autopilot::new_watch_files(&state, &s);
        for f in &files {
            let goal = ws.manifest.workspace.boot_prompt.clone().unwrap_or_else(|| "Process this file".into());
            self.kernel.log(format!("Watch folder: {f} landed"));
            self.run_prompt(&format!("{goal} (input: inbox/{f})"))?;
            s.seen.insert(f.clone());
        }
        if !files.is_empty() {
            s.save(&state)?;
        }
        Ok(files.len())
    }

    pub async fn shutdown(&self) {
        self.sandbox.eject_all().await;
        self.unmount().await;
    }
}
