//! The kernel: an async tokio worker that takes prompts, routes them to a
//! model, loads playbooks progressively, tracks the token budget, calls MCP
//! tools and streams every step to the UI as [`KernelEvent`]s.

pub mod autopilot;
pub mod budget;
pub mod playbooks;
pub mod providers;
pub mod router;
mod sim_run;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};

use crate::mcp_bus::Supervisor;
use crate::state::{Checkpoint, WorkspaceState};
use crate::workspace::Workspace;
use crate::Result;

pub use budget::TokenBudget;
pub use router::{ModelOption, Router};

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Done,
    Running,
    Pending,
    Queued,
    Error,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Preview {
    pub file: String,
    pub duration: String,
    pub resolution: String,
    pub quote: String,
    pub progress: f32,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Step {
    pub id: String,
    pub ts: i64,
    pub title: String,
    pub detail: String,
    pub status: StepStatus,
    /// "playbook" | "analysis" | "render" | "llm" | "tool" | "note"
    pub kind: String,
    /// Key-value settings shown in Details & History.
    pub params: Value,
    /// Monospace processing block (e.g. "Processing: clip_video | ...").
    pub processing: Option<String>,
    pub preview: Option<Preview>,
}

/// Everything the UI renders comes through here (Tauri event `kernel://event`).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KernelEvent {
    RunStarted { run_id: u64, title: String, model: String, simulated: bool },
    Step(Step),
    Draft { id: String, label: String, status: StepStatus, detail: String },
    Log { ts: i64, text: String },
    Save { ts: i64, text: String, status: StepStatus },
    Note { text: String },
    Budget(TokenBudget),
    RunFinished { run_id: u64, ok: bool },
    /// A deliverable entered the approval inbox (`autopilot:deliverable_ready`).
    DeliverableReady(autopilot::ApprovalItem),
    /// Approve / tweak / redo changed an item.
    ApprovalUpdated(autopilot::ApprovalItem),
    /// One MCP JSON-RPC round trip (`studio:syscall_trace`).
    Syscall(SyscallTrace),
    /// Boot-sequence progress while a cartridge launches.
    Launch { slug: String, stage: String, pct: u8 },
    /// Temporary sandbox session boot / update / eject.
    Sandbox(Box<crate::sandbox::SandboxEvent>),
}

#[derive(Debug, Clone, Serialize)]
pub struct SyscallTrace {
    pub id: String,
    pub ts: i64,
    pub app: String,
    pub method: String,
    pub request: Value,
    pub response: Value,
    pub ok: bool,
    pub ms: u64,
}

pub type EventSink = Arc<dyn Fn(KernelEvent) + Send + Sync>;

#[derive(Debug)]
pub enum KernelCommand {
    Run { prompt: String },
    Cancel,
}

pub struct Mounted {
    pub ws: Workspace,
    pub state: WorkspaceState,
}

pub struct Kernel {
    pub router: Mutex<Router>,
    pub budget: Mutex<TokenBudget>,
    pub mounted: Mutex<Option<Mounted>>,
    pub supervisor: Arc<Supervisor>,
    sink: EventSink,
    run_seq: AtomicU64,
    /// Incremented on cancel / unmount; a run stops when it sees a newer value.
    generation: AtomicU64,
    /// Delay between simulated steps (0 in tests).
    pub pace: Duration,
}

impl Kernel {
    pub fn new(router: Router, supervisor: Arc<Supervisor>, sink: EventSink, pace: Duration) -> Arc<Self> {
        Arc::new(Self {
            router: Mutex::new(router),
            budget: Mutex::new(TokenBudget::new(200_000)),
            mounted: Mutex::new(None),
            supervisor,
            sink,
            run_seq: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            pace,
        })
    }

    /// Start the command loop; returns the sender the shell uses.
    pub fn spawn(self: &Arc<Self>) -> mpsc::UnboundedSender<KernelCommand> {
        let (tx, mut rx) = mpsc::unbounded_channel::<KernelCommand>();
        let k = self.clone();
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    KernelCommand::Run { prompt } => {
                        let k2 = k.clone();
                        // Runs execute on their own task so Cancel stays responsive.
                        tokio::spawn(async move {
                            if let Err(e) = k2.run(&prompt).await {
                                k2.log(format!("Run failed: {e}"));
                            }
                        });
                    }
                    KernelCommand::Cancel => k.cancel(),
                }
            }
        });
        tx
    }

    pub fn emit(&self, ev: KernelEvent) {
        (self.sink)(ev)
    }

    pub fn log(&self, text: impl Into<String>) {
        self.emit(KernelEvent::Log { ts: now_ms(), text: text.into() });
    }

    pub fn cancel(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.log("Run cancelled");
    }

    fn current_gen(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    async fn charge(&self, n: u64) -> Result<()> {
        let snapshot = {
            let mut b = self.budget.lock().await;
            b.charge(n)?;
            *b
        };
        self.emit(KernelEvent::Budget(snapshot));
        Ok(())
    }

    /// Called by the studio on mount: resets the budget to the cartridge's
    /// window and charges the always-on context (brand voice, memory index,
    /// playbook index).
    pub async fn mount(&self, ws: Workspace, state: WorkspaceState) -> Result<()> {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let base = budget::estimate_tokens(&state.brand_voice.as_prompt())
            + budget::estimate_tokens(&playbooks::index(&ws.playbooks))
            + ws.manifest.memory.len() as u64 * 40;
        {
            let mut b = self.budget.lock().await;
            *b = TokenBudget::new(ws.manifest.settings.token_limit);
        }
        {
            let mut r = self.router.lock().await;
            r.select(&ws.manifest.settings.default_model);
        }
        *self.mounted.lock().await = Some(Mounted { ws, state });
        self.charge(base).await
    }

    pub async fn unmount(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.mounted.lock().await = None;
        let snapshot = {
            let mut b = self.budget.lock().await;
            b.reset();
            *b
        };
        self.emit(KernelEvent::Budget(snapshot));
    }

    /// Execute one prompt end to end.
    pub async fn run(self: &Arc<Self>, prompt: &str) -> Result<()> {
        let gen = self.current_gen();
        let run_id = self.run_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (provider, fell_back) = self.router.lock().await.route();
        let model_label = {
            let r = self.router.lock().await;
            r.options().into_iter().find(|o| o.id == r.selected()).map(|o| o.label).unwrap_or_default()
        };
        self.emit(KernelEvent::RunStarted {
            run_id,
            title: prompt.to_string(),
            model: model_label.clone(),
            simulated: provider.id() == "simulated",
        });
        if fell_back {
            self.emit(KernelEvent::Note {
                text: format!("No key for {model_label}; running on the Simulated provider"),
            });
        }

        // Progressive playbook loading.
        let (matched, system, tools) = {
            let m = self.mounted.lock().await;
            let Some(m) = m.as_ref() else {
                self.log("No workspace mounted");
                self.emit(KernelEvent::RunFinished { run_id, ok: false });
                return Ok(());
            };
            let matched: Vec<_> =
                playbooks::match_playbooks(prompt, &m.ws.playbooks).into_iter().map(|x| x.playbook.clone()).collect();
            let mut system = format!(
                "You are SkillBridge, running inside the `{}` workspace.\n{}\n{}",
                m.ws.manifest.workspace.name,
                m.state.brand_voice.as_prompt(),
                playbooks::index(&m.ws.playbooks)
            );
            for pb in &matched {
                system.push_str(&format!("\n\n## Playbook: {}\n{}", pb.name, pb.body));
            }
            // Domain isolation: only this cartridge's own CLI entrypoints are
            // offered; nothing from other workspaces is ever in context.
            let tools = sim_run::cartridge_tools(&m.ws);
            if !tools.is_empty() {
                system.push_str("\n\n## CLI tools in this cartridge (cwd = cartridge root, outputs to ./state/outputs)\n");
                for t in &tools {
                    system.push_str(&format!("- {}: `{}` {}\n", t.name, t.command, t.description));
                }
            }
            (matched, system, tools)
        };
        self.charge(budget::estimate_tokens(prompt)).await?;
        for pb in &matched {
            self.charge(playbooks::body_tokens(pb)).await?;
            self.emit(KernelEvent::Step(Step {
                id: format!("r{run_id}-pb-{}", pb.id),
                ts: now_ms(),
                title: format!("Loaded Playbook: {}", pb.name),
                detail: String::new(),
                status: StepStatus::Done,
                kind: "playbook".into(),
                params: json!({"playbook": pb.name, "triggers": pb.triggers, "tokens": playbooks::body_tokens(pb)}),
                processing: None,
                preview: None,
            }));
            self.log(format!("Loaded playbook {}", pb.name));
            self.pause().await;
        }

        let is_shorts = matched.iter().any(|p| p.id == "youtube-to-shorts");
        let is_repo = matched.iter().any(|p| p.id == crate::cartridge::MANUAL_ID);
        let ok = if provider.id() == "simulated" && is_shorts {
            sim_run::shorts(self, run_id, gen).await?
        } else if provider.id() == "simulated" && is_repo {
            sim_run::repo(self, run_id, prompt, &tools).await
        } else {
            self.llm_step(run_id, &*provider, &system, prompt).await
        };
        self.emit(KernelEvent::RunFinished { run_id, ok });
        Ok(())
    }

    async fn llm_step(
        &self,
        run_id: u64,
        provider: &dyn providers::LlmProvider,
        system: &str,
        prompt: &str,
    ) -> bool {
        let id = format!("r{run_id}-llm");
        let mut step = Step {
            id: id.clone(),
            ts: now_ms(),
            title: format!("Asking {}", provider.model()),
            detail: prompt.to_string(),
            status: StepStatus::Running,
            kind: "llm".into(),
            params: json!({"provider": provider.id(), "model": provider.model()}),
            processing: None,
            preview: None,
        };
        self.emit(KernelEvent::Step(step.clone()));
        let req = providers::ChatRequest {
            system: system.to_string(),
            messages: vec![providers::Message { role: "user".into(), content: prompt.to_string() }],
            max_tokens: 1024,
        };
        match provider.complete(&req).await {
            Ok(resp) => {
                let _ = self.charge(resp.output_tokens).await;
                step.status = StepStatus::Done;
                step.title = "Model response".into();
                step.detail = resp.text;
                step.params = json!({
                    "provider": provider.id(), "model": resp.model,
                    "input_tokens": resp.input_tokens, "output_tokens": resp.output_tokens
                });
                let text = step.detail.clone();
                self.emit(KernelEvent::Step(step));
                self.log(format!("{} replied ({} tokens)", provider.id(), resp.output_tokens));
                let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("Response").trim();
                let _ = self
                    .add_deliverable(autopilot::NewDeliverable {
                        title: first.trim_start_matches(['#', '*', ' ']).chars().take(60).collect(),
                        summary: text.chars().take(280).collect(),
                        kind: "text",
                        preview_path: None,
                        duration: None,
                        prompt: prompt.to_string(),
                    })
                    .await;
                true
            }
            Err(e) => {
                step.status = StepStatus::Error;
                step.title = "Model call failed".into();
                step.detail = e.to_string();
                self.emit(KernelEvent::Step(step));
                self.log(format!("Provider error: {e}"));
                false
            }
        }
    }

    pub(crate) async fn pause(&self) {
        if !self.pace.is_zero() {
            tokio::time::sleep(self.pace).await;
        }
    }

    pub(crate) fn cancelled(&self, gen: u64) -> bool {
        self.current_gen() != gen
    }

    /// Persist new parameters for a step and re-emit it.
    pub async fn update_step_params(&self, step_id: &str, params: Value) -> Result<Value> {
        let mut m = self.mounted.lock().await;
        let m = m.as_mut().ok_or_else(|| crate::Error::ws("no workspace mounted"))?;
        let mut merged = m.state.checkpoints.get(step_id).map(|c| c.params.clone()).unwrap_or_else(|| json!({}));
        if let (Some(dst), Some(src)) = (merged.as_object_mut(), params.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
            // Keep the derived duration consistent with start/end.
            if let (Some(s), Some(e)) = (
                dst.get("start_time").and_then(Value::as_str).and_then(parse_mmss),
                dst.get("end_time").and_then(Value::as_str).and_then(parse_mmss),
            ) {
                if e > s {
                    dst.insert("duration".into(), json!(format!("{} seconds", e - s)));
                }
            }
        }
        let label = m.state.checkpoints.get(step_id).map(|c| c.label.clone()).unwrap_or_else(|| step_id.to_string());
        m.state.checkpoints.upsert(Checkpoint {
            step_id: step_id.to_string(),
            label,
            params: merged.clone(),
            at: now_ms(),
        });
        m.state.save_checkpoints()?;
        self.log(format!("Updated settings for step {step_id}"));
        Ok(merged)
    }
}

/// "01:14" -> 74
pub fn parse_mmss(s: &str) -> Option<u32> {
    let (m, sec) = s.trim().split_once(':')?;
    Some(m.parse::<u32>().ok()? * 60 + sec.parse::<u32>().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mmss() {
        assert_eq!(parse_mmss("01:14"), Some(74));
        assert_eq!(parse_mmss("1:58"), Some(118));
        assert_eq!(parse_mmss("bad"), None);
    }
}
