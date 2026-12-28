//! The offline "Extract 3 Shorts from YouTube Video" run. It drives the real
//! pipeline pieces (MCP tool calls, asset graph, checkpoints, budget, events)
//! with simulated media so the app is explorable on first boot with no keys.

use std::sync::Arc;

use serde_json::json;

use super::{now_ms, Kernel, KernelEvent, Preview, Step, StepStatus};
use crate::state::{Asset, Checkpoint};
use crate::Result;

const SOURCE: &str = "youtube_raw.mp4";
const CLIP: &str = "short_hook_01.mp4";
/// Estimated transcript size for a ~12 minute talk.
const TRANSCRIPT_TOKENS: u64 = 28_400;

async fn tool(k: &Kernel, app: &str, tool: &str, args: serde_json::Value) {
    let started = std::time::Instant::now();
    let request = json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": tool, "arguments": args.clone()}});
    let res = k.supervisor.call_tool(app, tool, args).await;
    let (ok, response) = match &res {
        Ok(v) => (true, json!({"jsonrpc": "2.0", "result": v})),
        Err(e) => (false, json!({"jsonrpc": "2.0", "error": {"code": -32000, "message": e.to_string()}})),
    };
    k.emit(KernelEvent::Syscall(super::SyscallTrace {
        id: format!("sc{}", now_ms()),
        ts: now_ms(),
        app: app.to_string(),
        method: format!("tools/call {tool}"),
        request,
        response,
        ok,
        ms: started.elapsed().as_millis() as u64,
    }));
    match res {
        Ok(_) => k.log(format!("{app} › {tool}")),
        Err(e) => k.log(format!("{app} › {tool} skipped ({e})")),
    }
}

pub(super) async fn shorts(k: &Arc<Kernel>, run_id: u64, gen: u64) -> Result<bool> {
    macro_rules! check {
        () => {
            if k.cancelled(gen) {
                return Ok(false);
            }
        };
    }

    // 1. Fetch + analyze.
    tool(k, "Web Browser", "download_video", json!({"url": "https://youtube.com/watch?v=demo", "out": SOURCE})).await;
    tool(k, "Video Engine", "probe_media", json!({"file": SOURCE})).await;
    k.pause().await;
    check!();
    let analyze_id = format!("r{run_id}-analyze");
    k.emit(KernelEvent::Step(Step {
        id: analyze_id,
        ts: now_ms(),
        title: "Found best highlight clip from 01:14 to 01:58".into(),
        detail: "Identified high-engagement hook based on audience retention".into(),
        status: StepStatus::Done,
        kind: "analysis".into(),
        params: json!({"source": SOURCE, "candidates": 3, "best_start": "01:14", "best_end": "01:58", "signal": "audience retention"}),
        processing: None,
        preview: None,
    }));
    k.pause().await;
    check!();

    // 2. Render the vertical short, streaming progress.
    let render_id = format!("r{run_id}-render");
    let params = json!({
        "start_time": "01:14",
        "end_time": "01:58",
        "duration": "44 seconds",
        "format": "9:16 Vertical",
        "crop_mode": "Auto-Center focus",
        "target": "YouTube Shorts, TikTok"
    });
    {
        let mut m = k.mounted.lock().await;
        if let Some(m) = m.as_mut() {
            m.state.checkpoints.run = Some(format!("run-{run_id}"));
            m.state.checkpoints.upsert(Checkpoint {
                step_id: render_id.clone(),
                label: "Creating vertical short video".into(),
                params: params.clone(),
                at: now_ms(),
            });
            m.state.save_checkpoints()?;
        }
    }
    k.log("Started video rendering via Local Video Engine");
    tool(k, "Video Engine", "cut_clip", json!({"file": SOURCE, "start": "01:14", "end": "01:58"})).await;
    let ts = now_ms();
    for pct in [12u32, 38, 64, 87, 100] {
        check!();
        let done = pct == 100;
        let status_line = if done {
            "Status: 100% Complete → Saved to Project Library".to_string()
        } else {
            format!("Status: {pct}% Rendering…")
        };
        k.emit(KernelEvent::Step(Step {
            id: render_id.clone(),
            ts,
            title: "Creating vertical short video (44s)".into(),
            detail: String::new(),
            status: if done { StepStatus::Done } else { StepStatus::Running },
            kind: "render".into(),
            params: params.clone(),
            processing: Some(format!("Processing: clip_video | Source: {SOURCE} | 01:14 to 01:58\n{status_line}")),
            preview: Some(Preview {
                file: CLIP.into(),
                duration: "00:44".into(),
                resolution: "1080x1920".into(),
                quote: "[01:14] \"Here is how you actually build an MCP server...\"".into(),
                progress: pct as f32 / 100.0,
            }),
        }));
        if pct == 64 {
            tool(k, "Video Engine", "reframe_vertical", json!({"file": CLIP, "mode": "auto-center"})).await;
            tool(k, "Video Engine", "extract_audio", json!({"file": CLIP})).await;
            k.charge(TRANSCRIPT_TOKENS).await?;
            k.log("Extracted audio transcript");
        }
        k.pause().await;
    }
    check!();

    // 3. Record outputs.
    {
        let m = k.mounted.lock().await;
        if let Some(m) = m.as_ref() {
            let t = now_ms();
            m.state.graph.put(&Asset {
                id: SOURCE.into(),
                kind: "source_video".into(),
                path: format!("library/{SOURCE}"),
                meta: json!({"origin": "youtube"}),
                created_at: t - 1,
            })?;
            m.state.graph.put(&Asset {
                id: CLIP.into(),
                kind: "short".into(),
                path: format!("library/{CLIP}"),
                meta: json!({"duration_s": 44, "format": "9:16"}),
                created_at: t,
            })?;
            m.state.graph.link(SOURCE, CLIP, "cut_from")?;
        }
    }
    k.emit(KernelEvent::Save { ts: now_ms(), text: format!("{CLIP} (44s, saved to Project Library)"), status: StepStatus::Done });
    k.log("Saved clip to project library");
    k.pause().await;
    check!();

    k.emit(KernelEvent::Draft {
        id: format!("r{run_id}-draft-02"),
        label: "Draft 02".into(),
        status: StepStatus::Pending,
        detail: "Pending Transcoding".into(),
    });
    k.emit(KernelEvent::Save { ts: now_ms(), text: "Draft 02: Pending Transcoding".into(), status: StepStatus::Pending });
    k.emit(KernelEvent::Draft {
        id: format!("r{run_id}-draft-03"),
        label: "Draft 03".into(),
        status: StepStatus::Queued,
        detail: "Queued".into(),
    });
    k.emit(KernelEvent::Save { ts: now_ms(), text: "Draft 03: Queued".into(), status: StepStatus::Queued });

    // Drafts finish in the background and land in the approval inbox.
    k.pause().await;
    check!();
    for (n, detail) in [("02", "Transcoded, ready for approval"), ("03", "Rendered, ready for approval")] {
        k.emit(KernelEvent::Draft { id: format!("r{run_id}-draft-{n}"), label: format!("Draft {n}"), status: StepStatus::Done, detail: detail.into() });
    }
    let prompt = "Extract 3 Shorts from YouTube Video".to_string();
    for (title, summary, file, dur) in [
        ("Short #1: Core Hook", "\"Here is how you actually build an MCP server...\" 9:16, captions on", CLIP, "0:44"),
        ("Short #2: Differentiator", "Why single-vendor AI fails, cut from 04:10 to 05:02", "short_hook_02.mp4", "0:52"),
        ("Short #3: Summary", "The 45-second recap with a follow call-to-action", "short_hook_03.mp4", "0:45"),
    ] {
        let _ = k
            .add_deliverable(super::autopilot::NewDeliverable {
                title: title.into(),
                summary: summary.into(),
                kind: "video",
                preview_path: Some(format!("library/{file}")),
                duration: Some(dur.into()),
                prompt: prompt.clone(),
            })
            .await;
    }

    let memory_points = {
        let m = k.mounted.lock().await;
        m.as_ref().map(|m| m.ws.manifest.memory.len() * 4).unwrap_or(0)
    };
    k.emit(KernelEvent::Note { text: "Running on local Rust engine".into() });
    k.emit(KernelEvent::Note { text: format!("Model context refreshed, {memory_points} memory points saved") });
    Ok(true)
}

/// A CLI entrypoint of the mounted cartridge (from its helpers' `command`).
#[derive(Debug, Clone)]
pub struct CartridgeTool {
    pub name: String,
    pub command: String,
    pub description: String,
}

pub fn cartridge_tools(ws: &crate::workspace::Workspace) -> Vec<CartridgeTool> {
    ws.helpers
        .iter()
        .filter_map(|h| {
            let cmd = h.params.get("command")?.as_str()?.to_string();
            Some(CartridgeTool { name: h.name.clone(), command: cmd, description: h.description.clone() })
        })
        .collect()
}

/// Simulated run for a repo cartridge: pick the entrypoint that fits the
/// prompt and queue it for approval. Repo commands are never executed by the
/// simulated provider.
pub(super) async fn repo(k: &Arc<Kernel>, run_id: u64, prompt: &str, tools: &[CartridgeTool]) -> bool {
    let words: Vec<String> = prompt.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2).map(str::to_string).collect();
    let score = |t: &CartridgeTool| {
        let hay = format!("{} {} {}", t.name, t.description, t.command).to_lowercase();
        words.iter().filter(|w| hay.contains(w.as_str())).count()
    };
    let Some(best) = tools.iter().max_by_key(|t| score(t)) else {
        k.emit(KernelEvent::Note { text: "This cartridge has no detected entrypoints. Add one under Toolkit & Helpers.".into() });
        return true;
    };
    k.pause().await;
    k.emit(KernelEvent::Step(Step {
        id: format!("r{run_id}-entry"),
        ts: now_ms(),
        title: format!("Selected entrypoint: {}", best.name),
        detail: if best.description.is_empty() { "Matched from the repo manual".into() } else { best.description.clone() },
        status: StepStatus::Done,
        kind: "plan".into(),
        params: json!({"command": best.command, "working_dir": ".", "output_dir": "state/outputs"}),
        processing: None,
        preview: None,
    }));
    k.log(format!("Planned: {}", best.command));
    k.pause().await;
    k.emit(KernelEvent::Draft {
        id: format!("r{run_id}-exec"),
        label: "Command".into(),
        status: StepStatus::Pending,
        detail: format!("Awaiting approval: {}", best.command),
    });
    k.emit(KernelEvent::Note { text: "Simulated provider: repo commands are planned, never executed.".into() });
    let _ = k
        .add_deliverable(super::autopilot::NewDeliverable {
            title: format!("Run {}", best.name),
            summary: format!("Ready to run `{}` in the cartridge root; outputs go to state/outputs", best.command),
            kind: "command",
            preview_path: None,
            duration: None,
            prompt: prompt.to_string(),
        })
        .await;
    true
}
